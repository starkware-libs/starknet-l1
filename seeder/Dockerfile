# The image of the DNS seeder, `spq-seeder`: the arguments after the image's name are its flags
# (`seeder/README.md`). Apart from the node's images because the seeder is a Cargo workspace of its
# own. Built from the repository root, which holds the crates the seeder uses by path:
#
#   docker build -f seeder/Dockerfile -t <registry>/spq-seeder:<tag> .

# rustup installs the toolchain that rust-toolchain.toml pins. The base images are those of the root
# Dockerfile, pinned by digest: update them together.
FROM rust:slim-bookworm@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc AS build
WORKDIR /src
COPY . .
WORKDIR /src/seeder
RUN cargo build --release --locked

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
RUN useradd --uid 10001 --create-home spq && mkdir /data && chown 10001 /data
COPY --from=build /src/seeder/target/release/spq-seeder /usr/local/bin/spq-seeder
USER 10001
ENTRYPOINT ["/usr/local/bin/spq-seeder"]
