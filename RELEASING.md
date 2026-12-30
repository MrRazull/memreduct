# Building and releasing Mem Reduct Rust

## Version policy

The source of the Rust version is the `[package]` version in `rust/Cargo.toml`. Use `MAJOR.MINOR.PATCH` with numeric fields from 0 to 255, 255 and 65535 respectively. Bump the patch for fixes, the minor version for compatible features and the major version for incompatible changes. Never overwrite an existing tag or reuse a released number. Set the version, regenerate `rust/Cargo.lock` using `cargo generate-lockfile --offline` from `rust`, and add an entry to [CHANGELOG.md](CHANGELOG.md).

Both executables, CLI help and GUI, the ZIP manifest, MSI ProductVersion and `vMAJOR.MINOR.PATCH` tag use that version. PE fixed fields and the executable assembly manifest append a zero revision. The root `VERSION` file and `src/app.h` belong to the upstream C project. They are outside the Rust release channel. The internal names of the legacy portable profile and some build scripts retain `preview` for compatibility.

## Build

Use a native Windows developer shell with MSVC, the Windows SDK, PowerShell 7 and the pinned Rust toolchain from `rust/rust-toolchain.toml`. Use a fresh checkout with `git -c core.autocrlf=false clone` to preserve source bytes. Set the matching architecture for the shell and Rust target.

```powershell
$arch = 'x64'
$dir = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString('N'))
$native = @{ Architecture = $arch; Offline = $true; UseInheritedToolchain = $true }
./scripts/test-rust.ps1 @native -OutputDirectory "$dir/test-cli"
./scripts/test-rust.ps1 @native -Gui -OutputDirectory "$dir/test-gui"
./scripts/build-rust.ps1 @native -Component cli -OutputDirectory "$dir/cli"
./scripts/build-rust.ps1 @native -Component gui -OutputDirectory "$dir/gui"
$stage = ./scripts/package-rust-preview.ps1 -Architecture $arch -OutputDirectory "$dir/pkg" -PassThru -CliExe "$dir/cli/memreduct-rs.exe" -GuiExe "$dir/gui/memreduct-rs-gui.exe"
$pins = @{
    Architecture = $arch
    PackagePath = "$stage.zip"
    PackageSha256 = (Get-FileHash -LiteralPath "$stage.zip").Hash
    SourceSha256 = (Get-FileHash -LiteralPath "$stage-source.zip").Hash
}
./scripts/test-rust-msi.ps1 @pins
./scripts/package-rust-msi.ps1 @pins -OutputDirectory "$dir/msi"
```

The offline MSI test creates and inspects databases without installing anything. For ARM64 use `arm64` on a native ARM64 runner. The source bundle on the release page contains the application and MSI source archives for both architectures. Extract the MSI source ZIP into a subdirectory beside the matching portable ZIP and portable source ZIP. Follow `README-MSI.txt` to reproduce the installer from those two original files. The staged `-setup.msi` is byte-identical to `-unsigned.msi`.

## Release checks

1. Inspect the changes and the release number. Run the Windows workflow. Regular pushes test and package the app and inspect the MSI offline. A regular green build alone cannot supply release assets.
2. The full acceptance path runs on a reviewed direct push on `codex/rust-windows-preview` on disposable GitHub-hosted Windows machines. It is bound to the exact parent commit in the workflow, hosted scripts and `tests/hosted_cleanup.rs`. Only use it with permission for real memory cleanup and temporary accounts and MSI installation. The separate historical 84-run experiment is outside the release path.
3. Require both native jobs and inspect the individual steps. The first public installer uses a lower synthetic MSI version with the same files to exercise replacement and downgrade protection. Confirm preservation of user files, removal, the interactive install and cancel flow, and the independent MSI reproduction. Server 2022 can block per-user installation for a standard account with code 1625. Record a hosted-owner test separately in this case.
4. For a successful candidate, match the branch, workflow, run ID and commit against GitHub, verify artifact digests, and download the three artifact sets `memreduct-rs-preview-*`, `memreduct-rs-symbols-*` and `memreduct-rs-cleanup-*` into separate named directories. From the clean tested checkout, use the staging command below. It checks both architectures and publishes nothing.
5. Fast-forward `master` to the tested commit, confirm ordinary Windows CI, and tag that same commit. Create a draft release with the four downloads, corresponding sources and SHA-256 list. Verify the uploaded files against the staged files, publish the release and verify the download links. Keep signing status explicit. These builds are unsigned, so the trusted-distribution indicator `productionReady` remains false.

```powershell
$version = (Get-Content rust/Cargo.toml | Select-String '^version = "([^"]+)"$').Matches.Groups[1].Value
$commit = git rev-parse HEAD
./scripts/stage-rust-release.ps1 -ArtifactsDirectory $artifacts -OutputDirectory $destination -RunId $runId -Commit $commit -Tag "v$version"
```

## Upgrade model

The MSI uses per-user directories, native architecture-specific UpgradeCodes and a stable component identity per managed file. It schedules removal of a previous version after InstallInitialize, within the transaction. An upgrade requires rollback support. A newer product or a different build of the same version blocks installation. Running the original MSI again offers repair or removal. User profiles and logs are outside the managed file set. C and older Preview installations have separate identities.
