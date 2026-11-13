//! Architecture support. x86-64 is the first target; AArch64 and RISC-V
//! follow later behind the same interface.

#[cfg(target_arch = "x86_64")]
mod x86_64;
#[cfg(target_arch = "x86_64")]
pub use x86_64::*;
