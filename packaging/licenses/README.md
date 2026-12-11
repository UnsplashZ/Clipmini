# Upstream license texts

The published `objc2`-family crates resolved by Cargo do not contain license
files. The files in `objc2/` are reproduced verbatim from the same upstream
workspace at a fixed revision:

- Repository: <https://github.com/madsmtm/objc2>
- Revision: `ee9a7ada2131f5944b8750428e265c15632f2a19`
- Upstream commit: "Include license text in the repository"
- Files: `LICENSE.md`, `LICENSE-MIT.txt`, `LICENSE-APACHE.txt`,
  `LICENSE-ZLIB.txt`

The resolved crates point at several other revisions, but their `LICENSE.md`
was identical at every resolved revision; the revision above is the upstream
commit that added the full MIT, Apache-2.0 and Zlib texts.

`make-notices.swift` uses this set only for resolved packages whose Cargo
repository is `https://github.com/madsmtm/objc2` and whose published source has
no license file. It always includes the workspace `LICENSE.md`, then includes
the full texts named by the package's Cargo license expression. Other
repositories with missing license files fail the build with the package name
and repository instead of emitting metadata-only text.
