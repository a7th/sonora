# Sonora Patched Fork (`jam-soloist`)

Unofficial patched fork of [sonorahq/sonora](https://github.com/sonorahq/sonora), based on upstream commit `807f366` (version `0.51.x`).

## Patches

- **Jams while Soloist plays:** Enable starting, joining, leaving, viewing members, and peeking Spotify Jams while Soloist is the active playback device (`crates/spotify/src/connect/jam.rs`, `crates/spotify/src/connect/mod.rs`, `crates/state/src/devices.rs`).
- **Stale Jam UI fix:** Prevent stale "End Jam" state and incorrect owner labels after leaving a Jam or joining someone else's Jam.
- **Clean Soloist exit on Windows:** Tie the Soloist child process to a Windows job object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) in `crates/soloist/src/daemon.rs` so Soloist is terminated when Sonora exits.
- **Automatic Jam rejoin after restart:** Persist the active Jam join token in `%LOCALAPPDATA%\sonora-last-jam` and automatically rejoin the running Jam on startup.
- **Restore last played song at startup:** Activate the paired Soloist device at startup when no device is active so the last played song appears.

## Disclaimer & License

This fork is not affiliated with the upstream Sonora project. It is licensed under **GPL-3.0**, matching upstream.
