//! The DA14580's scanning firmware, guarded against malformed adverts.
//!
//! The chip's ROM copies an advert's data into a fixed-size report, taking its
//! length as the header's minus the six-byte advertiser address, unchecked: a
//! shorter packet wraps to some 250 bytes, overruns the heap and resets the chip.

const MD5: [u8; 16] = [0xf3, 0x2e, 0x6e, 0x2a, 0xdc, 0xaa, 0x31, 0x21, 0xaf, 0x5c, 0xdb, 0xcd, 0x47, 0xb1, 0xd5, 0x58];

/// Unused space after the firmware's settings.
const GUARD_AT: usize = 0x3e8;
/// Gives each received packet with a length outside 6..=37 the reserved type
/// 15, which the ROM drops, then goes on to the ROM's interrupt handler.
#[rustfmt::skip]
const GUARD: [u8; 52] = [
    0x0a, 0x4b, //       rx:   ldr  r3, =lld_evt_rx_isr
    0x00, 0xe0, //             b    start
    0x0a, 0x4b, //       end:  ldr  r3, =lld_evt_end_isr
    0x08, 0xb4, //       start: push {r3}
    0x07, 0x48, //             ldr  r0, =co_buf_env.rx_desc
    0x00, 0x68, //             ldr  r0, [r0]
    0x08, 0x21, //             movs r1, #8
    0x82, 0x88, //       next: ldrh r2, [r0, #4]     the packet's header
    0x93, 0x04, //             lsls r3, r2, #18
    0x9b, 0x0e, //             lsrs r3, r3, #26      its length
    0x06, 0x3b, //             subs r3, #6
    0x1f, 0x2b, //             cmp  r3, #31
    0x02, 0xd9, //             bls  valid
    0x0f, 0x23, //             movs r3, #15
    0x1a, 0x43, //             orrs r2, r3
    0x82, 0x80, //             strh r2, [r0, #4]
    0x2e, 0x30, //       valid: adds r0, #46
    0x01, 0x39, //             subs r1, #1
    0xf3, 0xd1, //             bne  next
    0x00, 0xbd, //             pop  {pc}
    0x40, 0x03, 0x08, 0x00, // co_buf_env.rx_desc
    0x3b, 0x66, 0x02, 0x00, // lld_evt_rx_isr
    0x2b, 0x66, 0x02, 0x00, // lld_evt_end_isr
];
/// The interrupt handlers' calls into the ROM, now to the guard's two entries.
/// Packets reach the ROM's parser from both: the receive interrupt comes every
/// fourth packet, and the end of a scan window takes those left over.
const CALLS: [(usize, [u8; 4]); 2] = [
    (0x2d4c, [0xfd, 0xf7, 0x4c, 0xfb]), // bl rx
    (0x2d82, [0xfd, 0xf7, 0x33, 0xfb]), // bl end
];

fn patch(image: &mut [u8]) {
    image[GUARD_AT..GUARD_AT + GUARD.len()].copy_from_slice(&GUARD);
    for (at, call) in CALLS {
        image[at..at + call.len()].copy_from_slice(&call);
    }
}

/// The firmware with the guard in it, if this is the one the guard fits.
pub fn guarded(stock: &[u8]) -> Option<Vec<u8>> {
    use md5::{Digest, Md5};
    (Md5::digest(stock).as_slice() == MD5).then(|| {
        let mut image = stock.to_vec();
        patch(&mut image);
        image
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where a Thumb BL at `at` goes.
    fn target(image: &[u8], at: usize) -> usize {
        let half = |at: usize| i32::from(u16::from_le_bytes([image[at], image[at + 1]]));
        let offset = ((half(at) & 0x7ff) << 21 >> 9) | (half(at + 2) & 0x7ff) << 1;
        (at as i32 + 4 + offset) as usize
    }

    #[test]
    fn both_interrupts_call_the_guard() {
        let mut image = vec![0xff; 31520];
        patch(&mut image);
        assert_eq!(target(&image, 0x2d4c), GUARD_AT);
        assert_eq!(target(&image, 0x2d82), GUARD_AT + 4);
        assert_eq!(image.iter().filter(|b| **b != 0xff).count(), GUARD.len() + 8);
    }

    #[test]
    fn other_firmware_is_left_alone() {
        assert_eq!(guarded(&[0xff; 31520]), None);
    }
}
