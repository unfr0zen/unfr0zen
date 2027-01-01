"""Install a unique direct API identity on an SSH-enabled unfr0zen thermostat."""

import argparse
import hashlib
import ipaddress
import secrets
import ssl
import subprocess
import tempfile
from pathlib import Path

import segno


def provision(host, replace):
    secret = secrets.token_hex(32)
    with tempfile.TemporaryDirectory() as tmp:
        key = Path(tmp) / "key.pem"
        cert = Path(tmp) / "cert.pem"
        subprocess.run(
            [
                "openssl",
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:prime256v1",
                "-nodes",
                "-days",
                "3650",
                "-subj",
                "/CN=unfr0zen",
                "-keyout",
                key,
                "-out",
                cert,
            ],
            check=True,
        )
        pin = hashlib.sha256(ssl.PEM_cert_to_DER_cert(cert.read_text())).hexdigest()
        # Send credentials on SSH stdin, never through argv or the repository.
        install = f"""set -eu
umask 077
cd /media/data
dir=nestlocal-mobile
test -x /etc/init.d/nestlocal
{"true" if replace else 'if test -e "$dir"; then echo "Already provisioned. Use --replace to revoke the previous phone." >&2; exit 1; fi'}
mkdir -p "$dir"
cd "$dir"
cat > key.pem.new <<'KEY'
{key.read_text().strip()}
KEY
cat > cert.pem.new <<'CERT'
{cert.read_text().strip()}
CERT
echo {hashlib.sha256(secret.encode()).hexdigest()} > pair.sha256.new
mv key.pem.new key.pem
mv cert.pem.new cert.pem
mv pair.sha256.new pair.sha256
rm -f phone.sha256
/etc/init.d/nestlocal restart
"""
        subprocess.run(["ssh", f"root@{host}", "sh -s"], input=install, text=True, check=True)
    return f"unfr0zen://pair?host={host}&device=nest&pin={pin}&token={secret}"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", type=ipaddress.IPv4Address)
    parser.add_argument(
        "--replace", action="store_true", help="Revoke the current phone and rotate the TLS certificate"
    )
    args = parser.parse_args()
    if not any(args.host in ipaddress.ip_network(net) for net in ("192.168.0.0/16", "10.0.0.0/8", "172.16.0.0/12")):
        parser.error("Use the thermostat's private IPv4 address")
    code = provision(args.host, args.replace)
    print("Scan once on home Wi-Fi within five minutes of service start.")
    segno.make_qr(code).terminal(compact=True)
