# Release workflow

The workflow builds Linux x86_64 and macOS arm64 binaries. A `workflow_dispatch`
run builds and uploads artifacts to the Actions run. Only a tag pushed to GitHub
publishes a GitHub Release. Pushed release tags must exactly match the
`pluto-cli` package version, including the `v` prefix.

## Manual dry run

Run the packaging workflow from `master` without publishing a release:

```sh
gh workflow run release.yml --ref master
gh run list --workflow release.yml
gh run download RUN_ID -n pluto-linux-x86_64 -D ./dist/linux
gh run download RUN_ID -n pluto-macos-arm64 -D ./dist/macos
```

The workflow checks the extracted binary version and embedded binary checksum
before uploading each artifact. It also checks the archive checksum from the
directory where users download the assets.

After downloading the Linux artifact, these commands verify the raw binary and
archive checksums:

```sh
cd dist/linux
sha256sum -c pluto-linux-x86_64.sha256
sha256sum -c pluto-linux-x86_64.tar.gz.sha256
```

For macOS, use `shasum -a 256 -c pluto-macos-arm64.tar.gz.sha256` from
`dist/macos`. Extract each archive into its own fresh directory, then verify
the embedded `pluto` file using the matching `pluto-*.sha256` file from inside
that directory. The Linux binary sidecar in the archive and the released raw
binary sidecar share a filename, so keep the raw asset outside the extraction
directory.

## Publish

For `pluto-cli` version `0.1.0`, push tag `v0.1.0`. The tag must point at the
source commit to publish. The workflow reruns the workspace test gates, builds
both targets, verifies both packages, and then creates the GitHub Release.

The Harbor integration downloads a raw Linux binary. Set
`PLUTO_RELEASE_URL` to the immutable release asset URL ending in
`/pluto-linux-x86_64`, and set `PLUTO_RELEASE_SHA256` to the first field in
`pluto-linux-x86_64.sha256`. The raw binary is byte-identical to the `pluto`
binary inside the Linux archive.
