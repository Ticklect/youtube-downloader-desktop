# YouTube Downloader Desktop

A free, open-source Windows x64 app for browsing public YouTube channels and saving videos, audio or captions you have permission to download.

**[Download for Windows](https://github.com/Ticklect/youtube-downloader-desktop/releases/latest)** · [v1.0 release notes and SHA-256](https://github.com/Ticklect/youtube-downloader-desktop/releases/tag/v1.0) · [Windows performance](docs/windows-performance.md)

## Christmas theme

**Coming in v1.1.** Choose **Christmas** in the footer. Toggle **Snow on / Snow off** to switch between animated snowfall and the same festive colours without motion. The Windows v1.0 download does not include this theme.

| Snow on | Snow off |
| :---: | :---: |
| ![Christmas theme with animated snow and a settling snowbank](docs/screenshots/christmas-snow-on.png) | ![The same Christmas theme with snowfall turned off](docs/screenshots/christmas-snow-off.png) |

Screenshots from the Windows v1.1 preview, using an empty test library.

## Quick start

1. Download and run the standalone Windows x64 EXE. No installer or separate tools are needed. Keep the third-party notices with the EXE.
2. Paste a channel, video or Shorts link in **Library**. For a channel, select the videos you want and click **Continue**.
3. Pick **Video**, **Audio MP3**, **Source audio** (no conversion) or **Captions**, then click **Start downloads**. Track progress, retry or find files in **Downloads**.

The app does not support private, members-only, login-restricted or DRM-protected content. Available formats and captions vary by upload.

<details>
<summary>More screenshots</summary>

| Library | Download settings |
| :---: | :---: |
| ![Video library with selection and filters](docs/screenshots/library.png) | ![Video, audio and caption options](docs/screenshots/options.png) |

| Downloads | Mono theme |
| :---: | :---: |
| ![Download progress and sample history](docs/screenshots/downloads.png) | ![Library in the Mono theme](docs/screenshots/mono-library.png) |

These Windows v1.0 screenshots use sample data and simulated download history.

</details>

## Windows and downloads

On first launch the app extracts its embedded yt-dlp, FFmpeg, FFprobe and Deno tools locally. Updates do not reset your saved library, settings or download history.

Version 1.0 is **Windows x64 only**. It has no installer and is not Authenticode-signed, so Windows may show a publisher or reputation warning. Only run an EXE obtained from a source you trust and verify its published SHA-256 when one is provided. Signing would require a trusted code-signing certificate; bundling dependencies does not remove Windows trust warnings.

## Responsible use and legal notice

**Only use this software to download material you are permitted to download.** For example, this may include videos you created, material for which you have the rights holder's permission, or content whose licence or applicable law permits downloading. Check the actual permissions before downloading: **a video being publicly viewable does not automatically mean you have permission to save or redistribute it.**

You are responsible for your own use of the software, including complying with copyright law, privacy rights, applicable regulations, and the terms of any platform or service you access. Do not use it to infringe someone else's rights or bypass DRM, paywalls, authentication, or other access restrictions. Downloading a file does not grant permission to republish or distribute it.

**Disclaimer:** This project is provided **"as is"**, without warranties, as described in the [AGPL-3.0 licence](LICENSE). To the extent permitted by applicable law, the authors and maintainers disclaim liability for misuse of the software, infringement by users, lost data, service restrictions, or other damage arising from its use. **This notice does not automatically remove legal liability or override rights and obligations that cannot legally be excluded.**

This is an independent project. It is **not affiliated with, sponsored by, or endorsed by YouTube or Google**. YouTube and Google names and marks belong to their respective owners.

## Build from source

Install stable Rust with MSVC and the Windows SDK/C++ build tools. From the repo root:

```powershell
cargo fmt --all -- --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package-windows.ps1 -Tag Local-Build
```

The packager verifies upstream checksums and produces a standalone EXE and third-party notices in `dist/`. Use a new tag for each build. See [Windows performance and verification](docs/windows-performance.md) for more detail.

## Other versions and licences

A separate **browser-only extension** is being developed as an alternative for people who do not want a desktop app. It is experimental, has different download limitations, and is **not included in this repository or release**. The old extension-plus-Python-helper project is retired; its source remains in Git history, not in the current desktop codebase.

This project's source is licensed under **[AGPL-3.0](LICENSE)**. The UI uses [Slint](https://slint.dev/) and includes its attribution under **About & legal**. The standalone package accompanies the complete project license and license texts for yt-dlp, FFmpeg, and Deno in its third-party notices file. See [third-party notices and upstream sources](docs/THIRD-PARTY-NOTICES.md) for attribution and license source links.
