# OnionAccelerator's Tor farm as a container, without Python: one static file, and tor.
#
#   ./build-static.sh
#   docker build -t onionaccelerator .
#   docker run -d --name oa-farm --network host -e OA_COUNT=8 onionaccelerator
#
# The SOCKS ports (127.0.0.1:OA_BASE_PORT ...) are bound to the container's loopback,
# which is the host's loopback under --network host and nobody else's. Publishing them
# with -p would not work, and would be the wrong thing to want: a SOCKS proxy that
# answers on an interface is an open relay into Tor for whoever can reach it.
FROM debian:trixie-slim

# Onion-service proof-of-work needs tor >= 0.4.8 built with the pow module; the farm warns at
# start-up if this one lacks it. For compressed RAR members, add unrar or 7zip.
RUN apt-get update \
    && apt-get install -y --no-install-recommends tor \
    && rm -rf /var/lib/apt/lists/*

COPY dist/onion-accelerator-linux-* /tmp/oa/
# The image's own processor, asked for rather than passed in: docker without buildx, as Ubuntu
# packages it, sets no TARGETARCH, and a default put the x86_64 file into an ARM image.
RUN install -m 755 "/tmp/oa/onion-accelerator-linux-$(uname -m)" /usr/local/bin/onion-accelerator \
    && rm -r /tmp/oa \
    && onion-accelerator --list-profiles >/dev/null

# Not root: the process backend needs no privilege, and a tor that can only write its own
# state directory is a smaller thing to get wrong.
RUN useradd --create-home --uid 10001 oa
USER oa
# Every mode writes logs/ under the current directory, so it has to be one this user owns.
WORKDIR /home/oa
ENV OA_COUNT=8 OA_BASE_PORT=5000
# Made here, by this user: a volume mounted where nothing exists belongs to root.
RUN mkdir -p -m 700 /home/oa/.local/state/onionaccelerator
VOLUME ["/home/oa/.local/state/onionaccelerator"]

# sh only so the two settings expand; exec makes the program PID 1, so SIGTERM from
# `docker stop` reaches --farm run, which shuts the instances down before it exits.
ENTRYPOINT ["sh", "-c", "exec onion-accelerator --farm run --farm-backend process --count \"$OA_COUNT\" --base-port \"$OA_BASE_PORT\" --bootstrap-timeout 300"]
