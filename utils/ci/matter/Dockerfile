# The Matter certification tests' image, for CI and for utils/matter/certify.py
# on a developer's machine: connectedhomeip's Python controller and test
# scripts at the SDK release of the Matter version nestlocal reports (its
# SpecificationVersion, 1.6.0), and the Rust toolchain that builds the
# nestlocal they test. CI builds it for amd64 and arm64 hosts and serves it
# from Docker Hub as unfr0zen/unfr0zen-matter.

FROM rust:1-trixie
ARG CHIP=v1.6.1.0
RUN apt-get update \
    && apt-get install -y --no-install-recommends git gcc g++ pkg-config libssl-dev libdbus-1-dev \
        libglib2.0-dev libavahi-client-dev ninja-build python3-venv python3-dev python3-pip unzip \
        libgirepository1.0-dev libcairo2-dev libreadline-dev \
    && rm -rf /var/lib/apt/lists/*
# The controller without Bluetooth, Wi-Fi PAF or WebRTC: it commissions
# nestlocal over IP. What the tests run from stays: the virtual environment
# with the controller's wheels, on the system's Python, the test scripts and
# the development attestation roots nestlocal's certificates chain to; not
# the build's download caches.
WORKDIR /chip
RUN git clone --depth 1 --branch "$CHIP" https://github.com/project-chip/connectedhomeip . \
    && python3 scripts/checkout_submodules.py --shallow --platform linux \
    && bash scripts/build_python.sh --enable_ble false --enable_webrtc false --install_virtual_env /opt/chip \
    && find . -mindepth 1 -maxdepth 1 ! -name src ! -name credentials -exec rm -rf {} + \
    && find src -mindepth 1 -maxdepth 1 ! -name python_testing -exec rm -rf {} + \
    && find credentials -mindepth 1 -maxdepth 1 ! -name development -exec rm -rf {} + \
    && rm -rf /root/.cipd-cache-dir /root/.cache
WORKDIR /
ENV PATH=/opt/chip/bin:$PATH
