//! Remote Command queue policy (pure). Volume repeats coalesce drop-oldest; when full
//! the oldest droppable entry goes; Play/Pause/Toggle are never dropped.

use super::protocol::RemoteCommand;
use serde::Serialize;
use std::collections::VecDeque;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CommandTicket {
    pub id: u64,
    pub command: RemoteCommand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandError {
    /// No phone, or AMS not (yet) subscribed.
    NotConnected,
    /// The player doesn't advertise it, or there is no Remote Command characteristic.
    Unsupported(RemoteCommand),
    /// Queue full of commands that must not be dropped.
    QueueFull,
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommandError::NotConnected => f.write_str("media service not connected"),
            CommandError::Unsupported(c) => write!(f, "command {c} not supported by the player"),
            CommandError::QueueFull => f.write_str("command queue full"),
        }
    }
}

impl std::error::Error for CommandError {}

#[derive(Debug, Clone, Copy)]
pub struct QueuedCommand {
    pub ticket: CommandTicket,
    /// When the user acted (SMTC button press), for t_btn latency.
    pub t_btn: Instant,
}

#[derive(Debug)]
pub struct CommandQueue {
    q: VecDeque<QueuedCommand>,
    cap: usize,
    volume_cap: usize,
}

impl CommandQueue {
    pub const DEFAULT_CAP: usize = 32;
    pub const DEFAULT_VOLUME_CAP: usize = 4;

    pub fn new(cap: usize, volume_cap: usize) -> Self {
        CommandQueue {
            q: VecDeque::with_capacity(cap),
            cap: cap.max(1),
            volume_cap: volume_cap.max(1),
        }
    }

    #[cfg(test)]
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.q.len()
    }

    pub fn pop(&mut self) -> Option<QueuedCommand> {
        self.q.pop_front()
    }

    pub fn clear(&mut self) -> usize {
        let n = self.q.len();
        self.q.clear();
        n
    }

    /// Enqueue; returns how many older entries were dropped to make room.
    pub fn push(&mut self, c: QueuedCommand) -> Result<usize, CommandError> {
        let mut dropped = 0;
        if c.ticket.command.is_volume() {
            let volumes = self
                .q
                .iter()
                .filter(|e| e.ticket.command.is_volume())
                .count();
            if volumes >= self.volume_cap {
                if let Some(i) = self.q.iter().position(|e| e.ticket.command.is_volume()) {
                    self.q.remove(i);
                    dropped += 1;
                }
            }
        }
        if self.q.len() >= self.cap {
            match self.q.iter().position(|e| !e.ticket.command.is_transport()) {
                Some(i) => {
                    self.q.remove(i);
                    dropped += 1;
                }
                None => return Err(CommandError::QueueFull),
            }
        }
        self.q.push_back(c);
        Ok(dropped)
    }

    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = &QueuedCommand> {
        self.q.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qc(id: u64, c: RemoteCommand) -> QueuedCommand {
        QueuedCommand {
            ticket: CommandTicket { id, command: c },
            t_btn: Instant::now(),
        }
    }

    fn cmds(q: &CommandQueue) -> Vec<RemoteCommand> {
        q.iter().map(|e| e.ticket.command).collect()
    }

    #[test]
    fn volume_repeats_drop_oldest_volume() {
        let mut q = CommandQueue::new(32, 2);
        q.push(qc(1, RemoteCommand::VolumeUp)).unwrap();
        q.push(qc(2, RemoteCommand::Play)).unwrap();
        q.push(qc(3, RemoteCommand::VolumeUp)).unwrap();
        assert_eq!(q.push(qc(4, RemoteCommand::VolumeDown)).unwrap(), 1);
        assert_eq!(
            cmds(&q),
            vec![
                RemoteCommand::Play,
                RemoteCommand::VolumeUp,
                RemoteCommand::VolumeDown
            ]
        );
    }

    #[test]
    fn transport_commands_never_dropped() {
        let mut q = CommandQueue::new(3, 4);
        q.push(qc(1, RemoteCommand::Play)).unwrap();
        q.push(qc(2, RemoteCommand::NextTrack)).unwrap();
        q.push(qc(3, RemoteCommand::Pause)).unwrap();
        // Full: the NextTrack is the only droppable entry.
        assert_eq!(q.push(qc(4, RemoteCommand::TogglePlayPause)).unwrap(), 1);
        assert_eq!(
            cmds(&q),
            vec![
                RemoteCommand::Play,
                RemoteCommand::Pause,
                RemoteCommand::TogglePlayPause
            ]
        );
        assert_eq!(
            q.push(qc(5, RemoteCommand::Play)),
            Err(CommandError::QueueFull)
        );
        assert_eq!(q.len(), 3);
    }

    #[test]
    fn rapid_next_is_kept_in_order() {
        let mut q = CommandQueue::new(32, 4);
        for i in 0..10 {
            q.push(qc(i, RemoteCommand::NextTrack)).unwrap();
        }
        let ids: Vec<u64> = std::iter::from_fn(|| q.pop().map(|c| c.ticket.id)).collect();
        assert_eq!(ids, (0..10).collect::<Vec<_>>());
    }
}
