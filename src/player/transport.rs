// SPDX-License-Identifier: GPL-3.0-or-later
//! What the user wants playback to do, and what callers were last told it
//! does. The two differ while a command is on its way, so neither can stand
//! in for the other.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum TransportIntent {
    Play,
    Pause,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerState {
    Stopped,
    Buffering,
    Paused,
    Playing,
}
