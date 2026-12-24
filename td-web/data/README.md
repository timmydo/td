# Wide prose fallback

td-web uses GNU Unifont 16.0.04, licensed under OFL 1.1, with public
domain glyphs from jiskan16 as noted in the upstream COPYING file.
The source is the same [GNU release](https://ftp.gnu.org/gnu/unifont/unifont-16.0.04/unifont_all-16.0.04.hex.gz)
pinned in td-compositor/assets/PROVENANCE.

The gzip SHA-256 is
`20e8b505f602488697979eefc69857f7f6106bceab702f5ac559f4f84e0e7494`.
The cold importer verifies the decompressed input against
`730472c02a75c8c7dd6e6a089d8d10f32c32b99f465f43d9992d8b12c4af640b`
before emitting 52,486 sorted 16×16 glyphs in td-font's wide format.
The resulting wide.bin SHA-256 is
`cd103bd359985459d7be0a14b08c317211a7b18259cc6badf283bd1c0c1ae73a`.

From the repository root, reproduce offline with the decompressed input
in the worktree scratch directory.

```text
d=.td-build-cache/agent-scratch
TD_UNIFONT="$PWD/$d/unifont.hex" rustc --edition=2021 td-web/tools/wide.rs -o "$d/wide"
"$d/wide" > "$d/wide.bin"
sha256sum "$d/wide.bin" td-web/data/wide.bin
```
