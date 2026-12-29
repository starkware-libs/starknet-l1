# The image of a Starknet L1 devnet prover and of its proving workers: the `spq-prover` binary
# and the entrypoint that turns a pod's environment into its command line
# (deploy/k8s/entrypoint.sh, ROLE=prover or ROLE=prover-worker). It is apart from the devnet image
# because the prover builds on the proving repo's nightly toolchain (prover/rust-toolchain.toml).
# Built from the repository root, which holds the stable crates the prover uses by path:
#
#   docker build -f prover/Dockerfile -t <registry>/spq-prover:<tag> .

#
# The image is for x86-64 machines with AVX2 (x86-64-v3), whose CPUs all have PCLMULQDQ too: Intel
# from Haswell on, and every AMD machine of GCE.
# On a CPU without AVX2 the binary dies of an illegal instruction, and GCE's N1
# family may still place a pod on one (Sandy Bridge, Ivy Bridge), so keep the prover's pods
# off N1 or build with `--build-arg TARGET_CPU=x86-64`. The families measured here have it:
# E2, C2D and N2. stwo compiles its AVX2
# code for the field and the FFT only when the target has it, and without it expect a proof to
# take about 1.6 times as long (6.2 s against 3.9 s on an e2-standard-32, 4.9 s against 2.9 s
# on a c2d-highcpu-32). For one CPU family, build with its name: on an Intel N2 with AVX-512,
# expect `--build-arg TARGET_CPU=x86-64-v4` to be about 13% faster again, and that binary
# dies on a CPU without AVX-512, so pin the pod to the family then.

# rustup installs the toolchain that prover/rust-toolchain.toml pins. The base images are pinned
# by digest, after the tag the digest was taken from; to update one, take the tag's current
# digest (`docker buildx imagetools inspect <tag>`).
FROM --platform=linux/amd64 rust:slim-bookworm@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc AS build
ARG TARGET_CPU=x86-64-v3
# For RocksDB, as in the root Dockerfile.
RUN apt-get update && apt-get install -y --no-install-recommends g++ libclang-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
WORKDIR /src/prover
# `RUSTFLAGS` replaces the flags of `.cargo/config.toml`, whose CPU would else win over this one.
# With the target named, the flags are the target's alone: build scripts and procedural macros run
# on the machine that builds the image, which may lack the instructions (an emulated one does).
RUN RUSTFLAGS="-C target-cpu=${TARGET_CPU} -C target-feature=+pclmulqdq" \
    cargo build --release --locked -p starknet-pq-prover --target x86_64-unknown-linux-gnu

# The binary runs on trixie, built on bookworm: its glibc 2.41 reads the machine's transparent huge
# page mode correctly, where bookworm's 2.36 compares the mode file without terminating it and can
# take `madvise` for no support, which leaves `hugetlb=1` below without effect (fixed in 2.38). A
# binary linked against an older glibc runs on a newer one.
FROM --platform=linux/amd64 debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS prover
RUN useradd --uid 10001 --create-home spq && mkdir /data && chown 10001 /data
COPY --from=build /src/prover/target/x86_64-unknown-linux-gnu/release/spq-prover /usr/local/bin/spq-prover
# The mode is set here, so the image does not depend on the mode of the file in the checkout.
COPY --chmod=0755 deploy/k8s/entrypoint.sh /usr/local/bin/spq-entrypoint
# The glibc allocator, set so a proving worker returns each proof's memory to the system. A proof
# drops its column buffers when it ends, but glibc raises its threshold for mapping a block on its
# own as blocks are freed, up to 32 MiB, and serves the buffers below it, 8 to 32 MiB each, from
# arenas that keep freed memory: four SLH-DSA-SHA2-128s leaves, with the two 128s leaves alone
# committed, then peaked at 116.8 GiB. With the threshold fixed at 1 MiB every buffer is mapped
# alone and unmapped when freed, and `hugetlb=1` puts it on transparent huge pages, so the next
# proof maps it again at little cost (design section 8.9).
# The huge pages take effect only where the machine's transparent huge page mode
# (`/sys/kernel/mm/transparent_hugepage/enabled`) is `madvise` or `always`; under `never` each
# proof faults its buffers in again on 4 KiB pages and takes about half as long again.
# Trixie's glibc 2.41 has both tunables.
ENV GLIBC_TUNABLES=glibc.malloc.mmap_threshold=1048576:glibc.malloc.hugetlb=1
USER 10001
ENTRYPOINT ["/usr/local/bin/spq-entrypoint"]
