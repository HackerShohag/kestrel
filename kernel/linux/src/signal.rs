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
pub const SIGVTALRM: u8 = 26;
pub const SIGPROF: u8 = 27;
pub const SIGWINCH: u8 = 28;
pub const SIGIO: u8 = 29;
pub const SIGSYS: u8 = 31;

/// The highest signal number.
pub const NSIG: u8 = 64;

/// Handler values with a meaning of their own.
pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

/// `sa_flags`.
pub const SA_SIGINFO: u64 = 0x4;
pub const SA_RESTORER: u64 = 0x0400_0000;
pub const SA_ONSTACK: u64 = 0x0800_0000;
pub const SA_NODEFER: u64 = 0x4000_0000;
pub const SA_RESETHAND: u64 = 0x8000_0000;
pub const SA_RESTART: u64 = 0x1000_0000;

/// The first real-time signal: from it on, every one sent is queued, not
/// merged with one already pending.
pub const SIGRTMIN: u8 = 32;

/// `si_code`: who sent a signal, and how.
pub const SI_USER: i32 = 0;
pub const SI_KERNEL: i32 = 0x80;
pub const SI_QUEUE: i32 = -1;
pub const SI_TKILL: i32 = -6;
/// `SIGCHLD`'s codes: what happened to the child.
pub const CLD_EXITED: i32 = 1;
pub const CLD_KILLED: i32 = 2;
pub const CLD_DUMPED: i32 = 3;
pub const CLD_TRAPPED: i32 = 4;
pub const CLD_STOPPED: i32 = 5;
pub const CLD_CONTINUED: i32 = 6;
/// `sigaction` flags for `SIGCHLD`: no reports of stops and continues, and
/// no zombies.
pub const SA_NOCLDSTOP: u64 = 0x1;
pub const SA_NOCLDWAIT: u64 = 0x2;

/// What comes with a signal: `siginfo_t`'s fields, as far as Kestrel
/// fills them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SigInfo {
    pub number: u8,
    pub code: i32,
    /// The sender's process and real user ID (`kill`, `sigqueue`), or the
    /// child's (`SIGCHLD`).
    pub pid: u32,
    pub uid: u32,
    /// `sigqueue`'s value, or `SIGCHLD`'s status.
    pub value: u64,
    /// The address a fault was at (`SIGSEGV`, `SIGBUS`...).
    pub address: Option<u64>,
}

impl SigInfo {
    /// A signal the kernel itself sends.
    pub fn kernel(number: u8) -> SigInfo {
        SigInfo {
            number,
            code: SI_KERNEL,
            pid: 0,
            uid: 0,
            value: 0,
            address: None,
        }
    }

    /// `SIGCHLD`: child `pid` (of user `uid`) exited, was killed, stopped
    /// or continued (`code`), with `status`.
    pub fn child(code: i32, pid: u32, uid: u32, status: i32) -> SigInfo {
        SigInfo {
            number: SIGCHLD,
            code,
            pid,
            uid,
            value: status as u32 as u64,
            address: None,
        }
    }

    /// A signal a process sent, with `kill` (`SI_USER`) or another way.
    pub fn from_process(number: u8, code: i32, pid: u32, uid: u32) -> SigInfo {
        SigInfo {
            number,
            code,
            pid,
            uid,
            value: 0,
            address: None,
        }
    }

    /// `siginfo_t` (128 bytes, the same on x86-64 and AArch64): number,
    /// errno, code, then at 16 either the fault address or the sender's
    /// pid and uid followed by the value or status.
    pub fn to_bytes(&self) -> [u8; 128] {
        let mut out = [0u8; 128];
        out[..4].copy_from_slice(&i32::from(self.number).to_le_bytes());
        out[8..12].copy_from_slice(&self.code.to_le_bytes());
        match self.address {
            Some(address) => out[16..24].copy_from_slice(&address.to_le_bytes()),
            None => {
                out[16..20].copy_from_slice(&self.pid.to_le_bytes());
                out[20..24].copy_from_slice(&self.uid.to_le_bytes());
                out[24..32].copy_from_slice(&self.value.to_le_bytes());
            }
        }
        out
    }

    /// What `rt_sigqueueinfo` passes: the code, pid, uid and value; the
    /// number is the call's own.
    pub fn from_bytes(number: u8, bytes: &[u8; 128]) -> SigInfo {
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
        SigInfo {
            number,
            code: word(8) as i32,
            pid: word(16),
            uid: word(20),
            value: u64::from_le_bytes(bytes[24..32].try_into().expect("8 bytes")),
            address: None,
        }
    }
}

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
    /// Terminate, leaving a core file if the process may.
    Core,
    Ignore,
    /// Stop the process until `SIGCONT`.
    Stop,
    Continue,
}

pub fn default_action(signal: u8) -> Default {
    match signal {
        SIGCHLD | SIGURG | SIGWINCH => Default::Ignore,
        SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => Default::Stop,
        SIGCONT => Default::Continue,
        SIGQUIT | SIGILL | SIGTRAP | SIGABRT | SIGBUS | SIGFPE | SIGSEGV | SIGXCPU | SIGXFSZ
        | SIGSYS => Default::Core,
        _ => Default::Terminate,
    }
}

/// The signals a process ignores with every action at its default: those
/// whose default is to be ignored, and `SIGCONT`, whose work is done when
/// it is sent.
pub const DEFAULT_IGNORED: u64 =
    1 << (SIGCHLD - 1) | 1 << (SIGURG - 1) | 1 << (SIGWINCH - 1) | 1 << (SIGCONT - 1);

/// The signals that stop a process.
pub const STOPS: u64 =
    1 << (SIGSTOP - 1) | 1 << (SIGTSTP - 1) | 1 << (SIGTTIN - 1) | 1 << (SIGTTOU - 1);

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
    fn siginfo_is_laid_out_as_linux_does() {
        let mut queued = SigInfo::from_process(40, SI_QUEUE, 7, 1000);
        queued.value = 0x1234;
        let bytes = queued.to_bytes();
        assert_eq!(&bytes[..4], &40i32.to_le_bytes());
        assert_eq!(&bytes[8..12], &(-1i32).to_le_bytes());
        assert_eq!(&bytes[16..20], &7u32.to_le_bytes());
        assert_eq!(&bytes[20..24], &1000u32.to_le_bytes());
        assert_eq!(&bytes[24..32], &0x1234u64.to_le_bytes());
        assert_eq!(SigInfo::from_bytes(40, &bytes), queued);
        let fault = SigInfo {
            address: Some(0xdead_0000),
            code: 1,
            ..SigInfo::kernel(SIGSEGV)
        };
        assert_eq!(&fault.to_bytes()[16..24], &0xdead_0000u64.to_le_bytes());
    }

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
