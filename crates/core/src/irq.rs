//! Interrupt vectors and their dispatch.

use crate::arch::apic;

/// First vector of the remapped legacy interrupt controllers. Their lines
/// are masked; only spurious interrupts can arrive here.
pub(crate) const VECTOR_LEGACY_BASE: u8 = 32;
/// First vector available to devices.
pub(crate) const VECTOR_DEVICE_BASE: u8 = 48;
/// Local APIC timer.
pub(crate) const VECTOR_TIMER: u8 = 0xF0;
/// Wakes a halted CPU so that it looks at its run queue.
pub(crate) const VECTOR_RESCHEDULE: u8 = 0xF1;
/// Asks a CPU to flush its translation cache.
pub(crate) const VECTOR_TLB_FLUSH: u8 = 0xF2;
/// Stops a CPU for good; sent on panic.
pub(crate) const VECTOR_HALT: u8 = 0xF3;
/// Local APIC spurious interrupt.
pub(crate) const VECTOR_SPURIOUS: u8 = 0xFF;

/// Handle interrupt `vector`. Called from trap entry with interrupts masked.
pub(crate) fn handle(vector: u8) {
    match vector {
        VECTOR_TIMER => {
            apic::end_of_interrupt();
            crate::time::on_tick();
            crate::task::on_tick();
        }
        VECTOR_RESCHEDULE => apic::end_of_interrupt(),
        VECTOR_TLB_FLUSH => {
            let irq = crate::sync::IrqGuard::new();
            crate::mm::vm::handle_flush_request(crate::cpu::local(&irq));
            apic::end_of_interrupt();
        }
        VECTOR_HALT => crate::arch::halt_loop(),
        // Spurious interrupts are not acknowledged.
        VECTOR_SPURIOUS => {}
        VECTOR_LEGACY_BASE..VECTOR_DEVICE_BASE => {}
        _ => {
            crate::warn!("unexpected interrupt on vector {}", vector);
            apic::end_of_interrupt();
        }
    }
}
