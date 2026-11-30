# Changelog

`lance-c` follows [Semantic Versioning](https://semver.org/). This changelog records release notes and summarizes earlier release lines. See the [GitHub releases page](https://github.com/lance-format/lance-c/releases) for downloads and published notes.

## 0.2.x

### 0.2.1

Uses Lance 15.0.0 from crates.io and retains the `v0.2.0` C ABI. The package includes the split headers and CMake consumer improvements from the preview series, with the same umbrella headers, library names and existing CMake targets. [Lance 15.0.0 on crates.io](https://crates.io/crates/lance/15.0.0)

CMake source/build migration for C++ wrapper users upgrading from `v0.2.0`. If your project includes `<lance/lance.hpp>` and relied on `LanceC::lance_c` to enable C++20, link `LanceC::lance_cpp`, or keep `LanceC::lance_c` and add `target_compile_features(my_app PRIVATE cxx_std_20)`.

When moving from a preview to the stable build, avoid restore if the current or target dataset version uses MemWAL. Lance 15.0.0 can commit a restored manifest while the shard state stays at its current version. LabelList indices built or updated on format 2.0 files can include child values stored under a null list. Directory namespace version listings still support ascending continuation tokens.

### 0.2.1 previews

The 0.2.1 preview series spans Lance 15 and Lance 16 prereleases while keeping the `v0.2.0` C ABI. It adds the published-export baseline and public type/signature checks, splits the C and C++ headers into domain declarations and opt-in inline definitions, and corrects CMake package and consumer linkage for installed and embedded builds. The `beta.8` build bundles Lance 16.0.0-beta.5, including the MemWAL restore refusal, the LabelList null-list fix, and optimizations for combined scalar filters and ascending directory version pages on ordered S3.

Published previews include [beta.1](https://github.com/lance-format/lance-c/releases/tag/v0.2.1-beta.1), [beta.2](https://github.com/lance-format/lance-c/releases/tag/v0.2.1-beta.2), [beta.3](https://github.com/lance-format/lance-c/releases/tag/v0.2.1-beta.3), [beta.4](https://github.com/lance-format/lance-c/releases/tag/v0.2.1-beta.4), [beta.5](https://github.com/lance-format/lance-c/releases/tag/v0.2.1-beta.5), [beta.6](https://github.com/lance-format/lance-c/releases/tag/v0.2.1-beta.6), [beta.7](https://github.com/lance-format/lance-c/releases/tag/v0.2.1-beta.7), and [beta.8](https://github.com/lance-format/lance-c/releases/tag/v0.2.1-beta.8). [Changes from v0.2.0 through beta.8](https://github.com/lance-format/lance-c/compare/v0.2.0...v0.2.1-beta.8)

### 0.2.0

The first stable release, published on 2026-11-20, after the [v0.2.0-beta.1 preview](https://github.com/lance-format/lance-c/releases/tag/v0.2.0-beta.1). It established the 0.2.x C ABI and the `v0.2.0` export baseline, and published prebuilt archives for Linux x86_64 and AArch64 (glibc 2.28+), macOS arm64, and Windows x64 and ARM64 with the static `/MT` CRT. The release completed C++20 wrapper coverage for the remaining C exports and added the binding version macros, opt-in diagnostic logging, and the installed-package consumer checks.

See the [v0.2.0 release notes](https://github.com/lance-format/lance-c/releases/tag/v0.2.0) and the [ABI compatibility](https://github.com/lance-format/lance-c/blob/main/docs/building-and-packaging.md#abi-compatibility) section for the contract that later releases preserve.

## 0.1.x

The 0.1.x development line (`v0.1.2` through `v0.1.9`) preceded the stable 0.2.0 baseline. These were development releases, not 0.2.0 previews; `v0.1.9` is a normal, non-prerelease tag. The header-only C++ RAII wrapper was already present in the early tags, and 0.2.0 completed wrapper coverage for the remaining C exports. The releases, archives and notes remain available on the [releases page](https://github.com/lance-format/lance-c/releases?q=v0.1), starting with [v0.1.2](https://github.com/lance-format/lance-c/releases/tag/v0.1.2) and ending with [v0.1.9](https://github.com/lance-format/lance-c/releases/tag/v0.1.9).

## Reporting a change

Record changes to the public C ABI, C++ wrapper behavior, and published package layout in the notes for the version that carries them. The release PR puts the complete notes under `### X.Y.Z` with the exact Cargo package version, including any prerelease suffix. The Release workflow uses that entry for the GitHub release body.
