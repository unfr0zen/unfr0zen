#!/bin/sh
# Start the Mac/Linux virtual display and a private LAN phone endpoint.
set -eu
cd "$(dirname "$0")/../.."
umask 077
dir="${NEST_SIM_DIR:-$PWD/.work/nest-simulator}"
host="${1:-}"
if [ -z "$host" ]; then
    case "$(uname)" in
        Darwin) host=$(ipconfig getifaddr "$(route -n get default | awk '/interface:/ {print $2; exit}')" || true) ;;
        Linux) host=$(ip -4 route get 1.1.1.1 | awk '{for(i=1;i<=NF;i++) if ($i=="src") print $(i+1)}') ;;
    esac
fi
if [ -z "$host" ]; then
    echo "Pass this computer's Wi-Fi IPv4 address as the first argument." >&2
    exit 1
fi
if ! command -v cargo >/dev/null && [ -x .work/cargo/bin/cargo ]; then
    export CARGO_HOME="$PWD/.work/cargo" RUSTUP_HOME="$PWD/.work/rustup" PATH="$PWD/.work/cargo/bin:$PATH"
fi
mkdir -p "$dir"
if [ ! -e "$dir/cert.pem" ]; then
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 3650 \
        -subj /CN=unfr0zen-simulator -keyout "$dir/key.pem" -out "$dir/cert.pem"
fi
exec cargo run --locked -p nestlocal --bin nestlocal --features simulator -- --simulate "$host" "$dir"
