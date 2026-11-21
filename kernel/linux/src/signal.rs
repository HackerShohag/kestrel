// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Signals: their numbers, what they do by default, and `struct
//! sigaction` as the kernel lays it out (the same on x86-64 and AArch64:
//! handler, flags, restorer, mask).

pub const SIGHUP: u8 = 1;
pub const SIGINT: u8 = 2;
pub const SIGQUIT: u8 = 3;
pub const SIGILL: u8 = 4;
pub const SIGTRAP: u8 = 5;
pub const SIGABRT: u8 = 6;
pub const SIGBUS: u8 = 7;
pub const SIGFPE: u8 = 8;
pub const SIGKILL: u8 = 9;
pub const SIGUSR1: u8 = 10;
pub const SIGSEGV: u8 = 11;
pub const SIGUSR2: u8 = 12;
pub const SIGPIPE: u8 = 13;
pub const SIGALRM: u8 = 14;
pub const SIGTERM: u8 = 15;
pub const SIGCHLD: u8 = 17;
pub const SIGCONT: u8 = 18;
pub const SIGSTOP: u8 = 19;
pub const SIGTSTP: u8 = 20;
pub const SIGTTIN: u8 = 21;
pub const SIGTTOU: u8 = 22;
pub const SIGURG: u8 = 23;
pub const SIGXCPU: u8 = 24;
pub const SIGXFSZ: u8 = 25;
pub const SIGWINCH: u8 = 28;

/// The highest signal number.
pub const NSIG: u8 = 64;

/// Handler values with a meaning of their own.
pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

/// `sa_flags`.
pub const SA_SIGINFO: u64 = 0x4;
pub const SA_RESTORER: u64 = 0x0400_0000;
pub const SA_NODEFER: u64 = 0x4000_0000;
pub const SA_RESETHAND: u64 = 0x8000_0000;
pub const SA_RESTART: u64 = 0x1000_0000;

/// The bit of `signal` in a signal set.
pub fn bit(signal: u8) -> u64 {
    1 << (signal - 1)
}

/// Signals that cannot be caught, blocked or ignored.
pub const UNBLOCKABLE: u64 = 1 << (SIGKILL - 1) | 1 << (SIGSTOP - 1);

/// What a signal does when nobody handles it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Default {
    Terminate,
    Ignore,
    /// Stop the process. Without job control yet, the signal is ignored.
    Stop,
    Continue,
}

pub fn default_action(signal: u8) -> Default {
    match signal {
        SIGCHLD | SIGURG | SIGWINCH => Default::Ignore,
        SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => Default::Stop,
        SIGCONT => Default::Continue,
        _ => Default::Terminate,
    }
}

/// The signals a process ignores with every action at its default: those
/// whose default is to be ignored, and, without job control yet, to stop
/// or continue.
pub const DEFAULT_IGNORED: u64 = 1 << (SIGCHLD - 1)
    | 1 << (SIGURG - 1)
    | 1 << (SIGWINCH - 1)
    | 1 << (SIGCONT - 1)
    | 1 << (SIGSTOP - 1)
    | 1 << (SIGTSTP - 1)
    | 1 << (SIGTTIN - 1)
    | 1 << (SIGTTOU - 1);

/// The signals `actions` (indexed by number - 1) ignore.
pub fn ignored(actions: &[Action]) -> u64 {
    actions
        .iter()
        .zip(1..=NSIG)
        .filter(|(action, number)| match action.handler {
            SIG_IGN => true,
            SIG_DFL => DEFAULT_IGNORED & bit(*number) != 0,
            _ => false,
        })
        .fold(0, |mask, (_, number)| mask | bit(number))
}

/// One entry of `rt_sigaction`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, core::default::Default)]
pub struct Action {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}

impl Action {
    pub const SIZE: usize = 32;

    pub fn from_bytes(bytes: &[u8; Self::SIZE]) -> Action {
        let word = |index: usize| {
            u64::from_le_bytes(bytes[8 * index..8 * index + 8].try_into().expect("8 bytes"))
        };
        Action {
            handler: word(0),
            flags: word(1),
            restorer: word(2),
            mask: word(3),
        }
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0; Self::SIZE];
        for (index, word) in [self.handler, self.flags, self.restorer, self.mask]
            .iter()
            .enumerate()
        {
            out[8 * index..8 * index + 8].copy_from_slice(&word.to_le_bytes());
        }
        out
    }
}

/// How a process ended, encoded for `wait4`: the code shifted up a byte,
/// or the signal in the low byte.
pub fn wait_status(code: Option<u8>, signal: Option<u8>) -> u32 {
    match (code, signal) {
        (_, Some(signal)) => u32::from(signal),
        (Some(code), None) => u32::from(code) << 8,
        (None, None) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_and_statuses_are_laid_out_as_linux_does() {
        let action = Action {
            handler: 0x401000,
            flags: SA_SIGINFO | SA_RESTORER,
            restorer: 0x402000,
            mask: bit(SIGINT),
        };
        let bytes = action.to_bytes();
        assert_eq!(&bytes[..8], &0x401000u64.to_le_bytes());
        assert_eq!(&bytes[24..], &2u64.to_le_bytes());
        assert_eq!(Action::from_bytes(&bytes), action);
        assert_eq!(wait_status(Some(7), None), 0x700);
        assert_eq!(wait_status(None, Some(SIGSEGV)), 11);
        assert_eq!(default_action(SIGCHLD), Default::Ignore);
        assert_eq!(default_action(SIGTERM), Default::Terminate);
        assert_eq!(bit(SIGKILL) & UNBLOCKABLE, bit(SIGKILL));
        let mut actions = [Action::default(); NSIG as usize];
        assert_eq!(ignored(&actions), DEFAULT_IGNORED);
        actions[usize::from(SIGINT - 1)].handler = SIG_IGN;
        actions[usize::from(SIGCHLD - 1)].handler = 0x401000;
        assert_eq!(
            ignored(&actions),
            DEFAULT_IGNORED & !bit(SIGCHLD) | bit(SIGINT)
        );
    }
}
