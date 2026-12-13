# Lighter container image

Build the Linux tarball first. The OCI packager reads its binaries and notices, then
adds one layer to the digest-pinned distroless base from the dependency cache. It
writes both the Docker and OCI image manifests into the same archive. The build
works offline once `fetch-deps` and the Linux distribution build have completed.

```sh
target=x86_64-unknown-linux-gnu
cargo xtask package-linux --target "$target" --format tar
cargo xtask package-oci --target "$target"
```

For ARM64, use `aarch64-unknown-linux-gnu` and the `arm64` archive. The
[packager](../../xtask/src/package_oci.rs) keeps the CLI, its headless plugin host,
both conversion workers, FFmpeg, ffprobe and qpdf under `/opt/lighter`.

## Convert files

Run the following in the directory holding `photo.jpg`, adjusting the version and
archive path to match the release.

```sh
docker load --input /path/to/lighter-1.0.0-oci-amd64.tar
docker run --rm --pull=never --network none --user "$(id -u):$(id -g)" \
  -v "$PWD:/data" localhost/lighter:1.0.0 photo.jpg
```

With rootless Podman, use `podman` in both commands and add `--userns=keep-id`
to `podman run` so your host account owns the output. The default container user
is UID 65532. Configuration, history and scratch files use the container's
temporary storage. Only the files in the mounted directory persist after removal.

The default server command listens on port 8080 and requires an access token for
its non-loopback address. Run `docker run --rm localhost/lighter:1.0.0 serve --help`
for server options.

## Verify an archive

On a Linux runner with Docker or Podman and no existing Lighter image tags, run

```sh
cargo xtask verify-install --artifact target/packages/1.0.0/oci/lighter-1.0.0-oci-amd64.tar
```

The verifier loads the archive, converts five files with networking disabled, checks
that the server refuses unauthenticated startup and removes the temporary tags.
