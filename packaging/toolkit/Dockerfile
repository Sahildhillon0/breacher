# Toolkit image for Breacher's container backend (Stage 18, #20): the install-at-setup tools baked
# into an image, so a containerized sandbox has them. It shares one tool list with the host path by
# running packaging/toolkit/setup.sh. Build from the repository root:
#
#   docker build -f packaging/toolkit/Dockerfile -t breacher-toolkit .
#
# Ghidra is large, so it is left out by default; include it with:  --build-arg WITH_GHIDRA=1
FROM ubuntu:24.04
ARG WITH_GHIDRA=
COPY packaging/toolkit/setup.sh /tmp/setup.sh
RUN bash /tmp/setup.sh ${WITH_GHIDRA:+--ghidra} \
 && rm -rf /tmp/setup.sh /var/lib/apt/lists/*
