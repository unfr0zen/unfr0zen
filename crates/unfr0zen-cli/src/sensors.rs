//! Read the live settings inode from a gen 3 or Thermostat E NAND backup, including journal replay.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use nest_sensors::Roster;
use ubifs::ubi::{EcHeader, VidHeader, VtblRecord, UBI_LAYOUT_VOLUME_ID, UBI_VTBL_RECORD_SIZE};

const MIB: u64 = 1 << 20;
const BLOCK: u64 = 128 << 10;
const PAGE: usize = 2048;

fn settings(file: &mut File) -> io::Result<Vec<u8>> {
    if file.metadata()?.len() != 512 * MIB {
        return Err(io::Error::other("expected a 512 MiB gen 3 or Thermostat E backup"));
    }
    let mut headers = [0; 2 * PAGE];
    let mut mapped = BTreeMap::new();
    for pos in (4 * MIB..504 * MIB).step_by(BLOCK as usize) {
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut headers)?;
        let Ok(ec) = EcHeader::parse(&headers) else { continue };
        if (ec.vid_hdr_offset, ec.data_offset) != (PAGE as u32, headers.len() as u32) {
            continue;
        }
        let vid = &headers[PAGE..];
        let Ok(v) = VidHeader::parse(vid) else { continue };
        let sequence = u64::from_be_bytes(vid[40..48].try_into().unwrap());
        if v.copy_flag != 0 {
            if u64::from(v.data_size) > BLOCK - headers.len() as u64 {
                continue;
            }
            let mut data = vec![0; v.data_size as usize];
            file.read_exact(&mut data)?;
            if ubifs::crc::crc32(&data) != v.data_crc {
                continue;
            }
        }
        let slot = mapped.entry((v.vol_id, v.lnum)).or_insert((sequence, pos));
        if sequence > slot.0 {
            *slot = (sequence, pos);
        }
    }
    let mut read_leb = |pos| -> io::Result<Vec<u8>> {
        file.seek(SeekFrom::Start(pos + headers.len() as u64))?;
        let mut bytes = vec![0; BLOCK as usize - headers.len()];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    };
    let mut tables: Vec<_> =
        mapped.range((UBI_LAYOUT_VOLUME_ID, 0)..=(UBI_LAYOUT_VOLUME_ID, 1)).map(|(_, v)| *v).collect();
    tables.sort_unstable_by(|a, b| b.cmp(a));
    let mut volume = None;
    for (_, pos) in tables {
        let leb = read_leb(pos)?;
        for (id, raw) in leb.as_chunks::<UBI_VTBL_RECORD_SIZE>().0.iter().take(128).enumerate() {
            let Ok(record) = VtblRecord::parse(raw) else { continue };
            if record.name.get(..usize::from(record.name_len)) == Some(b"user-config") && record.upd_marker == 0 {
                volume = Some((id as u32, record.reserved_pebs));
                break;
            }
        }
        if volume.is_some() {
            break;
        }
    }
    let (id, size) = volume.ok_or_else(|| io::Error::other("no user-config volume"))?;
    if size < 3 || u64::from(size) > 500 * MIB / BLOCK {
        return Err(io::Error::other("invalid user-config size"));
    }
    let mut lebs = vec![None; size as usize];
    for ((_, lnum), (_, pos)) in mapped.range((id, 0)..=(id, u32::MAX)) {
        let slot = lebs.get_mut(*lnum as usize).ok_or_else(|| io::Error::other("invalid user-config block"))?;
        *slot = Some(read_leb(*pos)?);
    }
    // The master areas are append-only between erases. Open the most recent
    // CRC-valid master from either copy, at the head of the reader's first area.
    let master = lebs[1..3]
        .iter()
        .flatten()
        .flat_map(|leb| leb.chunks(PAGE))
        .filter_map(|page| {
            let (node, header) = ubifs::media::parse_node(page, page.len(), "master").ok()?;
            (header.node_type == ubifs::media::UBIFS_MST_NODE && node.len() == ubifs::media::UBIFS_MST_NODE_SZ)
                .then_some((header.sqnum, node))
        })
        .max_by_key(|(sequence, _)| *sequence)
        .ok_or_else(|| io::Error::other("no valid user-config master"))?
        .1
        .to_vec();
    lebs[1] = Some(master);
    let fs = ubifs::Ubifs::new(lebs).map_err(io::Error::other)?;
    if fs.is_dirty() && fs.journal.is_none() {
        return Err(io::Error::other("unreadable user-config journal"));
    }
    let ino = fs
        .lookup("/settings.config")
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("no settings.config"))?;
    let node = fs.ino_node(ino).map_err(io::Error::other)?.ok_or_else(|| io::Error::other("missing settings inode"))?;
    if node.size > 16 * MIB {
        return Err(io::Error::other("oversize settings.config"));
    }
    fs.read_file(ino, node.size).map_err(io::Error::other)
}

pub fn export(image: &Path, out: &Path) -> io::Result<String> {
    let roster = Roster::capture(&settings(&mut File::open(image)?)?)?;
    let dir = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut tmp, &roster)?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(out)?;
    Ok(format!("Saved {} paired sensors to {}", roster.sensors.len(), out.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ubifs::{tree::Inode, ubinize};
    #[test]
    fn exports_the_live_settings_to_a_new_private_file() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("nand");
        let out = dir.path().join("pairings");
        let xml = br#"<settings><s key="kryptonite.18B4300000000001.key" value="00112233445566778899aabbccddeeff"/></settings>"#;
        let root = Inode::dir(0o755, vec![("settings.config".into(), Inode::file(0o600, xml.to_vec()))]);
        let payload =
            ubifs::mkfs::mkfs(&root, &ubifs::MkfsOptions::new(PAGE as u32, (BLOCK - 2 * PAGE as u64) as u32, 100))
                .unwrap()
                .to_vec();
        let vol = ubinize::Volume {
            vol_id: 5,
            vol_type: ubinize::VolType::Dynamic,
            vol_name: "user-config".into(),
            vol_alignment: 1,
            vol_flags: None,
            bytes: payload.len() as u64,
            image: Some(payload),
        };
        let bytes = ubinize::build_image(&ubinize::Options::new(BLOCK as u32, PAGE as u32), &[vol]).unwrap();
        let mut file = File::create(&image).unwrap();
        file.set_len(512 * MIB).unwrap();
        file.seek(SeekFrom::Start(4 * MIB)).unwrap();
        file.write_all(&bytes).unwrap();
        export(&image, &out).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(out.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        let saved = std::fs::read(&out).unwrap();
        let recovered: Roster = serde_json::from_slice(&saved).unwrap();
        assert_eq!(recovered.sensors[0].key, "ABEiM0RVZneImaq7zN3u/w==");
        assert!(export(&image, &out).is_err());
        assert_eq!(std::fs::read(out).unwrap(), saved);
    }
}
