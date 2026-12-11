# Windows Beta measurements, 11 December 2026

Compared the published 19 November standalone EXE with the standalone source build on the same Windows x64 PC (Ryzen 7 5800X). Each run used isolated app data. The first run had no extracted tools. The next five used that same session. Times measure process launch to the visible named application window, sampled every 10 ms. They exclude the small winit event window. CPU and working set were sampled four seconds after the window appeared. CPU is cumulative process time, not idle CPU usage.

| Measurement | Published | Source build |
| --- | ---: | ---: |
| EXE bytes | 161,306,112 | 157,341,184 |
| First window, empty session | 2,341 ms | 271 ms |
| Warm window, empty session, median | 576 ms | 279 ms |
| Warm CPU, empty session, median | 625 ms | 719 ms |
| Warm working set, empty session, median | 254 MiB | 251 MiB |
| First window, 1,000 cached thumbnails | 2,909 ms | 293 ms |
| Warm window, 1,000 cached thumbnails, median | 1,087 ms | 299 ms |
| Warm CPU, 1,000 cached thumbnails, median | 1,594 ms | 1,172 ms |
| Warm working set, 1,000 cached thumbnails, median | 451 MiB | 280 MiB |

The window opens while the tools are verified. Downloading waits for verification. A separate installed-EXE verification took 1.34 seconds with an empty runtime directory and 361 ms with the tools present. The build retains SHA-256 verification on every launch. Compiling sha2 for speed reduced the time to hash the same 142 MB payload from 288 to 60 ms in a three-run isolated probe. First-launch extraction skips one redundant read of all four tools and checks the staged files before publishing them.

Run `scripts/benchmark-startup.ps1 -Executable <path>` from PowerShell. Add `-Thumbnail <jpeg>` for the 1,000-row synthetic library. The fixture used one 320 by 180 JPEG at 1,000 distinct paths. Results include normal system noise. The empty-session CPU regression warrants further profiling.

### Channel and download checks

One Windows UI Automation run per build loaded YouTube, Google, then YouTube again. Time from invoking Load to a saved matching 200-video page, polling every 20 ms, was 3,947 / 4,342 / 4,531 ms before and 4,246 / 4,741 / 32 ms after. A recent page can be reused for 60 seconds when switching channels. Refreshing the current channel always fetches it. Fresh network requests showed no speedup. A live scroll test expanded 200 rows to 209 and retained five selections.

The original 360p Big Buck Bunny test failed with HTTP 403. The new GUI saved 46,364,938 bytes. FFprobe reported 634.624 seconds of AV1 video with AAC audio. A separate restart recovered two jobs and saved both a video and the 30,760,667-byte AAC source stream. A cancellation run persisted both cancellations and left no test workers. These tests do not establish an increase in sustained network throughput.

New jobs use up to three transfer slots. Fragment limits depend on the running job count. A throttling or transport failure reduces new work, then each success restores one slot. This is failure feedback, not live bandwidth estimation. Existing transfers are left alone. Fragment concurrency only affects segmented streams.

### Verification

Rust and Slint remain in place. The main measured gains came from scheduling tool verification off the UI thread and restricting thumbnail work to the viewport and nearby rows. The tests gave no reason to replace the UI framework. The source build embeds the verified yt-dlp 2026.12.06 executable with FFmpeg, FFprobe and Deno from the published package.

93 enabled tests passed. The 17 ignored cases are manual benchmarks. Formatting, Clippy with warnings denied, the release build, both verification runs, mouse and keyboard interaction, session restoration, queue history, an empty queue and 18 window and theme cases passed. The first two pointer runs were interrupted by cursor movement. The full rerun passed on an idle desktop.

### Raw startup samples

Each row contains the first launch followed by the five warm launches.

| Session | Build | Window ms | CPU ms | Working set KiB |
| --- | --- | --- | --- | --- |
| empty | baseline | 2341, 575, 589, 576, 594, 533 | 1843.75, 968.75, 671.875, 593.75, 625, 562.5 | 260260, 270836, 260704, 259528, 259764, 260060 |
| empty | final | 271, 268, 279, 298, 284, 253 | 1687.5, 859.375, 718.75, 765.625, 625, 593.75 | 258208, 262508, 257008, 256296, 256560, 256500 |
| large | baseline | 2909, 1071, 1087, 1086, 1102, 1098 | 2265.625, 1593.75, 2125, 1500, 1125, 1859.375 | 455284, 461624, 462752, 453556, 451816, 464728 |
| large | final | 293, 299, 291, 281, 314, 325 | 1765.625, 1421.875, 1484.375, 734.375, 734.375, 1171.875 | 281748, 291504, 286500, 281620, 283988, 287640 |
