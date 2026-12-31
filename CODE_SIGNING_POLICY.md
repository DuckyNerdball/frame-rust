# Code Signing Policy

Free code signing for official Windows builds of **frame-rust** is provided by [SignPath.io](https://signpath.io), with a code signing certificate issued by the [SignPath Foundation](https://signpath.org).

## Scope of Signed Artifacts

Only official Windows binaries and installers built directly from this repository (`aliumutidiz/frame-rust`) via GitHub Actions are eligible for code signing:

- `frame-rust.exe` (desktop manager application)
- `bin/frame-tools.exe` (wallpaper worker binary)
- `frame-rust-*-win64-setup.msi` (Windows Installer package)

Third-party runtime libraries bundled in releases (such as `bin/libmpv-2.dll`, LGPL-2.1) and user/community wallpapers are **never** signed with the project certificate.

## Build Provenance & Security

- All release artifacts are built exclusively from source in this public GitHub repository (`aliumutidiz/frame-rust`) through GitHub Actions workflows (`.github/workflows/release.yml`).
- Release artifacts include `SHA256SUMS.txt` checksums and GitHub Actions build provenance attestations (`actions/attest-build-provenance`).
- Every pull request is validated by automated CI checks (`cargo fmt`, `cargo clippy -- -D warnings`, full unit/integration tests, and MSI install/self-update tests) before merging.
- Multi-Factor Authentication (MFA) is enforced on GitHub and SignPath accounts with repository write or signing approval permissions.

## Team & Roles

| Role | GitHub Account | Responsibility |
| --- | --- | --- |
| **Maintainer / Committer / Approver** | [@aliumutidiz](https://github.com/aliumutidiz) | Repository ownership, code review, release tagging, and manual signing approval |

Community contributors submit changes exclusively through pull requests, which are reviewed and merged by the maintainer after CI passes.

## Privacy Policy

**frame-rust** does **not** collect, store, or transmit telemetry, analytics, crash reports, advertising identifiers, or personal user data.

- All wallpaper settings, playlists, shader caches, and thumbnails are stored locally on the user's device.
- Network requests occur only for user-visible features:
  - Checking for new releases and downloading verified updates from GitHub Releases (`api.github.com` / `github.com`).
  - Browsing or downloading wallpapers when the user explicitly opens **Discover** (Steam Workshop, Wallhaven, NASA, Wikimedia, MotionBGs, Wallsflow) or imports a YouTube URL.
  - Reading the favorites of the Steam profile set in the settings, only when **Import** is pressed there (`steamcommunity.com`).
  - Fetching the weather for the city set in a weather widget, only while such a widget is on the desktop (Open-Meteo).
- No personal data or usage statistics are sent to the maintainer or any third party.
