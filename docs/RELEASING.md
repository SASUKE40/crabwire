# Releasing

## Once per repository

1. **Website:** Settings → Pages → Source: "GitHub Actions". Then run the "Website" workflow, or push a change to `site/`.
2. **Container image:** GitHub can create the package as private. After the first release, open the package `crabwire` → Package settings → Change visibility → Public.

## Each release

1. Set `version` in `Cargo.toml`, run `cargo check` so that `Cargo.lock` follows, and merge to `main`. Wait for a green CI run.
2. Tag that commit and push the tag:

   ```sh
   git tag v0.1.0
   git push origin v0.1.0
   ```

The "Release" workflow then:

1. stops if the tag is not `v` plus the version in `Cargo.toml`;
2. runs the CI checks and builds all programs;
3. writes `SHA256SUMS` and attests the build provenance of every file;
4. creates the GitHub Release with generated notes, only if everything before succeeded;
5. builds the container image from the released Linux programs and pushes it as `<version>`, and as `latest` if it is the latest release.

A release becomes `latest`, for downloads and for the image, only if no published release has a higher version. So a fix for an older line, such as `v0.1.9` after `v0.2.0`, leaves `latest` alone. A version with a hyphen, such as `v0.2.0-rc.1`, becomes a pre-release and never changes `latest`.

The base images and the workflow actions are pinned by digest and by commit. Update them by hand now and then.

To try the builds without a release, start the "Release" workflow by hand on `main`: it tests and builds, and publishes nothing.

If a job fails for an outside reason, use "Re-run failed jobs". If the source has to change after the GitHub Release exists, release a new version; do not move the tag.

## Files of a release

The names hold no version, so links under `/releases/latest/download/` keep working.

| File | For |
| --- | --- |
| `crabwire-x86_64-unknown-linux-musl.tar.gz` | Linux x86-64, static |
| `crabwire-aarch64-unknown-linux-musl.tar.gz` | Linux ARM64, static |
| `crabwire-aarch64-apple-darwin.tar.gz` | macOS on Apple silicon |
| `crabwire-x86_64-apple-darwin.tar.gz` | macOS on Intel |
| `crabwire-x86_64-pc-windows-msvc.zip` | Windows x86-64 |
| `install.sh`, `install.ps1` | installers |
| `runta.sh` | runs Crabwire on [Runta](RUNTA.md) |
| `SHA256SUMS` | checksums of all files above |

`runta.sh` installs one fixed version of the Runta CLI. To move to a newer one, change `cli_version` and the three checksums in it: `npm view runta-linux-x64@<version> dist.integrity` gives each in base64, and the script holds them in hex.

The programs are not signed with an Apple or Microsoft certificate.

## Check a release

```sh
curl -fsSL https://github.com/SASUKE40/crabwire/releases/latest/download/install.sh | sh
gh attestation verify crabwire-x86_64-unknown-linux-musl.tar.gz --repo SASUKE40/crabwire
docker run --rm ghcr.io/sasuke40/crabwire --version
```

The installers read `CRABWIRE_VERSION` and `CRABWIRE_INSTALL_DIR`. For a test against a local copy of the files, set `CRABWIRE_BASE_URL=http://127.0.0.1:<port>` and serve them under `latest/download/`:

```sh
CRABWIRE_BASE_URL=http://127.0.0.1:8000 CRABWIRE_INSTALL_DIR=/tmp/crabwire-test sh install.sh
```

## Container notes

First start and sign-in:

```sh
docker run -d --name crabwire -p 8870:8870 -v crabwire:/data ghcr.io/sasuke40/crabwire
docker exec crabwire crabwire login-link
```

The second command prints a one-time link that works for five minutes. Run it again for a new one. With `compose.yaml` the commands are `docker compose up -d` and `docker compose exec crabwire crabwire login-link`.

- The address is `http://localhost:8870` until `CRABWIRE_PUBLIC_URL` is set. Set it for a public HTTPS address and for another host port. On a hosting platform set `CRABWIRE_DEPLOY_PLATFORM` to `fly`, `render`, `koyeb` or `railway` as well; the address then comes from the platform, or the server stops and asks for `CRABWIRE_PUBLIC_URL`.
- The program runs as user 65532. A named volume needs no preparation; a host directory mounted at `/data` must be writable by that user.
- Before a new version first opens the data, it saves a copy of the database and the keys in `/data/backups/auto`. `backup.keep` and `backup.max_age_days` limit these copies. `crabwire restore FILE --force`, run with the earlier version while the server is stopped, brings one back.
- The owner key is created in `/data` on first start, so the volume holds secrets.
- Put a configuration file at `/data/config/crabwire.yaml` or mount it at `/config/crabwire.yaml`.
- The image has no shell.
- The health check runs `crabwire status`.

Build the image from local source, on x86-64 Linux with `musl-tools` installed:

```sh
rustup target add x86_64-unknown-linux-musl
cargo build --release --locked --target x86_64-unknown-linux-musl
mkdir -p dist/amd64
cp target/x86_64-unknown-linux-musl/release/crabwire dist/amd64/
docker build -t crabwire .
```
