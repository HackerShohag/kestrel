// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Boot-time self-test. `cargo xtask test` boots the kernel in QEMU and
//! checks that every test here passes.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::bootinfo::{KERNEL_BASE, PHYS_MAP_BASE};
use kestrel_core::mm::page_table::{PageSize, PteFlags};
use kestrel_core::mm::{PAGE_SIZE, frame, kspace};
use kestrel_core::sync::SpinLock;
use kestrel_core::task::{self, Task};
use kestrel_core::{arch, boot, console, cpu, kprintln, time};

type Test = fn() -> Result<(), String>;

const TESTS: &[(&str, Test)] = &[
    ("boot info is sane", boot_info),
    ("breakpoint trap returns", breakpoint),
    ("heap: small objects", heap_small),
    ("heap: large blocks return to the frame pool", heap_large),
    ("heap: collections", heap_collections),
    ("kernel address space layout", address_space),
    ("clock and timer tick", clock),
    ("every CPU is online", cpus_online),
    ("console: a late sink gets the log", console_sinks),
    (
        "tasks run before a scheduling policy exists",
        tasks_without_policy,
    ),
    ("scheduling policy registers", register_policy),
    ("tasks run on other CPUs and can be joined", tasks_join),
    ("park and unpark", park_unpark),
    ("spinning tasks are preempted on every CPU", preemption),
    ("sleep is not early", timing::sleep_is_not_early),
    ("many sleepers on every CPU", timing::many_sleepers),
    ("park with a timeout", timing::park_with_timeout),
    (
        "early wakes leave no timers",
        timing::early_wakes_leave_no_timers,
    ),
    (
        "idle CPUs take no timer interrupts",
        timing::idle_cpus_take_no_timer_interrupts,
    ),
    ("real-time tasks run first", classes::real_time_runs_first),
    ("real-time priorities", classes::real_time_priorities),
    ("fair weights share the CPU", classes::weights_share_the_cpu),
    ("idle class runs last", classes::idle_class_runs_last),
    ("memory policy registers", memory::policy_registers),
    (
        "core groups: CPUs follow demand",
        cores::cores_follow_demand,
    ),
    (
        "core groups: a dedicated control CPU",
        cores::dedicated_control_core,
    ),
    (
        "each CPU counts its idle time",
        cores::each_cpu_counts_its_idle_time,
    ),
    ("mutex excludes", sync::mutex_excludes),
    ("read-write lock", sync::rwlock_readers_and_writers),
    ("condition variables: bounded queue", sync::condvar_queue),
    ("semaphore limits", sync::semaphore_limits),
    ("wait queue", sync::wait_queue),
    ("channel between CPUs", sync::channel_between_cpus),
    ("lock-order checker", sync::lock_order_checker),
    (
        "RCU: readers never see freed values",
        rcu::readers_never_see_freed_values,
    ),
    (
        "RCU: grace periods end with idle and busy CPUs",
        rcu::grace_period_with_idle_and_busy_cpus,
    ),
    (
        "a preemption guard holds the CPU",
        rcu::preemption_guard_holds_the_cpu,
    ),
    (
        "RCU: callbacks wait for readers",
        rcu::callbacks_wait_for_readers,
    ),
    (
        "lockup detector: a CPU with interrupts masked is found",
        rcu::lockup_detector_finds_a_masked_cpu,
    ),
    (
        "heap: allocation storm across CPUs",
        memory::allocation_storm,
    ),
    ("frames are recycled", memory::frames_are_recycled),
    (
        "blocks larger than any piece of memory",
        memory::blocks_larger_than_any_piece,
    ),
    (
        "large blocks freed with a lock held",
        memory::large_blocks_with_a_lock_held,
    ),
    (
        "the address of a large block used again",
        memory::an_address_used_again,
    ),
    (
        "large blocks from memory in pieces",
        memory::blocks_from_memory_in_pieces,
    ),
    (
        "capabilities: rights are enforced",
        caps::rights_are_enforced,
    ),
    (
        "capabilities: stale handles are refused",
        caps::stale_handles_are_refused,
    ),
    (
        "capabilities: granting needs the right",
        caps::granting_needs_the_right,
    ),
    (
        "capabilities: lookups during changes",
        caps::lookups_during_changes,
    ),
    ("recovery: a panic is caught", domains::a_panic_is_caught),
    (
        "recovery: nested and repeated faults",
        domains::nested_and_repeated_faults,
    ),
    (
        "recovery: what a fault leaves behind",
        domains::what_a_fault_leaves_behind,
    ),
    (
        "recovery: a fault under a domain's spin lock",
        isolation::a_fault_under_a_domains_spin_lock_is_recovered,
    ),
    (
        "recovery: kernel work inside a domain is finished",
        isolation::kernel_work_inside_a_domain_is_finished,
    ),
    (
        "recovery: a stop just as a call begins or ends",
        isolation::a_stop_as_a_call_begins_or_ends,
    ),
    (
        "recovery: a stop while a call hands over values",
        isolation::a_stop_while_a_call_hands_over_values,
    ),
    (
        "recovery: a stop while looking at values",
        isolation::a_stop_while_looking_at_values,
    ),
    ("domains contain faults", domains::domains_contain_faults),
    (
        "domains: a life ends with its last call",
        isolation::a_life_ends_with_its_last_call,
    ),
    (
        "domains: a fault gives the memory back",
        domains::a_faulted_domain_gives_its_memory_back,
    ),
    (
        "domains: a pointer into a dead domain faults",
        domains::a_pointer_into_a_dead_domain_faults,
    ),
    (
        "domains: a memory limit holds",
        domains::a_domain_cannot_take_all_memory,
    ),
    (
        "domains: what the kernel owns survives",
        domains::what_the_kernel_owns_survives_a_domain,
    ),
    (
        "domains: a call that comes too late is refused",
        domains::a_call_too_late_is_refused,
    ),
    (
        "domains: calls in flight keep their heap",
        domains::calls_in_flight_keep_their_heap,
    ),
    (
        "exchange heap: values, handles, reuse",
        exchange::values_live_on_the_exchange_heap,
    ),
    (
        "exchange heap: a value crosses without being copied",
        exchange::a_value_crosses_without_being_copied,
    ),
    (
        "exchange heap: a domain's values die with it",
        exchange::a_domains_values_die_with_it,
    ),
    (
        "exchange heap: a stale handle is refused",
        exchange::a_stale_handle_is_refused,
    ),
    (
        "exchange heap: a value in use is not pulled away",
        exchange::a_value_in_use_is_not_pulled_away,
    ),
    (
        "exchange heap: a loan ends with its owner",
        isolation::a_loan_ends_with_its_owner,
    ),
    (
        "DMA: a lease outlives its space",
        isolation::a_dma_lease_outlives_its_space,
    ),
    (
        "exchange heap: all CPUs at once",
        exchange::exchange_values_from_every_cpu,
    ),
    (
        "interfaces: a service keeps its state",
        interfaces::a_service_keeps_its_state,
    ),
    (
        "interfaces: a fault ends the state, a restart rebuilds it",
        interfaces::a_fault_ends_the_state_and_restart_rebuilds_it,
    ),
    (
        "interfaces: buffers move through an interface",
        interfaces::an_interface_moves_buffers,
    ),
    (
        "interfaces: callers on every CPU take turns",
        interfaces::callers_on_every_cpu_take_turns,
    ),
    (
        "supervision: a hung call is stopped",
        supervision::a_hung_call_is_stopped,
    ),
    (
        "supervision: restarts, and giving up",
        supervision::a_supervisor_restarts_and_gives_up,
    ),
    (
        "supervision: device claims end with their domain",
        device::claims_end_with_their_domain,
    ),
    (
        "supervision: every injected fault is recovered",
        supervision::every_injected_fault_is_recovered,
    ),
    (
        "tier 2: a program serves requests",
        tier2::a_program_serves_requests,
    ),
    (
        "tier 2: its faults are contained",
        tier2::its_faults_are_contained,
    ),
    ("tier 2: a hang is stopped", tier2::a_hang_is_stopped),
    (
        "pci: functions are found and guarded",
        pci::functions_are_found_and_guarded,
    ),
    (
        "pci: functions end with their domain",
        pci::functions_end_with_their_domain,
    ),
    (
        "pci: registers are mapped once",
        pci::registers_are_mapped_once,
    ),
    (
        "dma: a device reaches only its buffers",
        pci::dma_reaches_only_its_buffers,
    ),
    (
        "dma: copies arrive whole at any offset and length",
        pci::dma_copies_arrive_whole,
    ),
    (
        "dma: numbers are never seen half written",
        direct::numbers_are_never_seen_half_written,
    ),
    ("pci: a device's MSI arrives", pci::msi_arrives),
    (
        "pci: a device's legacy interrupt arrives",
        pci::intx_arrives,
    ),
    ("driver: a driver drives edu", driver::a_driver_drives_edu),
    #[cfg(target_arch = "x86_64")]
    (
        "dma: a device cannot raise interrupts by writing",
        pci::dma_cannot_raise_interrupts,
    ),
    (
        "dma: DMA ends with its domain",
        pci::dma_ends_with_its_domain,
    ),
    (
        "keys: domains are kept out of each other",
        keys::domains_are_kept_out_of_each_other,
    ),
    (
        "tier 1: every injected fault is recovered",
        tier1::every_injected_fault_is_recovered,
    ),
    (
        "fs: the initramfs is unpacked",
        fs::the_initramfs_is_unpacked,
    ),
    ("fs: files work in the kernel", fs::files_work_in_the_kernel),
    ("linux: a static program runs", linux::a_static_program_runs),
    (
        "linux: SEM_UNDO takes back one sum per semaphore",
        ipc::undo_takes_back_one_sum,
    ),
    (
        "linux: exits and faults come back",
        linux::exits_and_faults_come_back,
    ),
    (
        "waits: traffic of others wakes nobody",
        waits::traffic_of_others_wakes_nobody,
    ),
    ("waits: no wake-up is lost", waits::no_wake_up_is_lost),
    (
        "linux: a brief writer to a FIFO is noticed",
        waits::a_brief_writer_is_noticed,
    ),
    ("tty: typed lines are read", tty::typed_lines_are_read),
    ("tty: lines can be edited", tty::lines_can_be_edited),
    (
        "tty: a program reads the terminal",
        tty::a_program_reads_the_terminal,
    ),
    (
        "block: every CPU uses its own queue",
        block::every_cpu_uses_its_own_queue,
    ),
    (
        "lfs: files outlive their mount",
        block::files_outlive_their_mount,
    ),
    ("lfs: /data is mounted", block::data_is_mounted),
    ("busybox: a shell script runs", busybox::a_shell_script_runs),
    (
        "busybox: an ext2 file system on a loop device",
        busybox::an_ext2_file_system_on_a_loop_device,
    ),
    (
        "busybox: loopback is up and answers ping",
        busybox::ping_over_loopback,
    ),
    (
        "busybox: the shell reads the terminal",
        busybox::the_shell_reads_the_terminal,
    ),
    ("executors start", futures::executors_start),
    (
        "domains: a timer outlives its domain",
        domains::a_timer_outlives_its_domain,
    ),
    (
        "domains: a task stopped in its sleep is gone",
        domains::a_task_stopped_in_its_sleep_is_gone,
    ),
    (
        "domains: finished tasks keep no stack",
        domains::finished_tasks_keep_no_stack,
    ),
    ("thousands of futures on all CPUs", futures::many_futures),
    (
        "futures run ahead of busy tasks",
        futures::futures_run_ahead_of_busy_tasks,
    ),
    ("async sleep", futures::async_sleep),
    (
        "a future is never polled twice at once",
        futures::never_polled_twice_at_once,
    ),
    (
        "kestrel-rfl: platform devices come from the device tree",
        rfl::devices_come_from_the_tree,
    ),
    (
        "kestrel-rfl: a driver maps registers, takes an interrupt, unbinds",
        rfl::a_driver_binds_and_unbinds,
    ),
    (
        "kestrel-rfl: a PCI driver takes interrupts and does DMA",
        rfl::a_pci_driver_takes_interrupts_and_does_dma,
    ),
    (
        "user mode: syscalls, exceptions, demand mapping",
        user::syscalls_and_exceptions,
    ),
    (
        "user mode: hostile requests are refused",
        user::hostile_requests_are_refused,
    ),
    (
        "user mode: address spaces are freed",
        user::address_spaces_are_freed,
    ),
    (
        "user mode: vector registers survive preemption",
        user::vector_state_survives_preemption,
    ),
    (
        "user mode: unmap reaches other CPUs",
        user::unmap_reaches_other_cpus,
    ),
    (
        "user mode: a range is unmapped with one flush",
        user::unmap_range_is_one_flush,
    ),
    (
        "user mode: scattered pages are unmapped with one flush",
        user::scattered_pages_are_one_flush,
    ),
    (
        "user mode: a page unmapped while a CPU was away is gone on its return",
        user::a_page_unmapped_while_away_is_gone_on_return,
    ),
    (
        "user mode: an NMI finds its CPU whatever the program's GS base",
        user::an_nmi_in_user_mode_finds_its_cpu,
    ),
    (
        "user mode: the last handle frees the address space",
        user::last_handle_frees_the_address_space,
    ),
    (
        "user mode: a CPU waiting for a spin lock answers flushes",
        user::lock_waiter_answers_flushes,
    ),
    #[cfg(target_arch = "x86_64")]
    ("devices: port claims", device::port_claims),
    (
        "devices: an interrupt line wakes a driver task",
        device::interrupt_line_wakes_a_task,
    ),
    ("devices: memory-mapped registers", device::device_memory),
    (
        "devices: an interrupt wakes a future",
        device::interrupt_wakes_a_future,
    ),
    // Last: from here on the kernel's drivers hold their devices, which
    // the tests above claim directly.
    ("drivers: the built-in drivers start", rtc::drivers_start),
    (
        "rtc: rtc0 sets the wall clock",
        rtc::rtc0_sets_the_wall_clock,
    ),
    ("rtc: rtc0's alarm fires", rtc::rtc0_alarm_fires),
    (
        "busybox: hwclock reads and sets rtc0",
        busybox::hwclock_reads_and_sets_rtc0,
    ),
    ("qcom: the command DB answers", rtc::cmd_db_answers),
    (
        "qcom: RPMh votes for the crystal",
        rtc::rpmh_votes_for_the_crystal,
    ),
    ("qcom: the SDM845 GCC comes up", rtc::gcc_sdm845_comes_up),
    (
        "qcom: the TLMM and the regulators come up",
        rtc::tlmm_and_regulators_come_up,
    ),
    (
        "qcom: the PMIC arbiter finds the PMICs",
        rtc::spmi_arbiter_comes_up,
    ),
    (
        "input: frames reach /dev/input/eventN",
        input::evdev_delivers_frames,
    ),
    (
        "input: fingers in slots reach /dev/input/eventN",
        input::fingers_reach_evdev,
    ),
    ("input: held keys repeat", input::held_keys_repeat),
    (
        "tty: a serial port's terminal reads what it sends",
        tty::serial_port_terminal,
    ),
    (
        "i2c: BusyBox's i2c tools talk to the stub's chip",
        i2c::the_tools_talk_to_the_stub,
    ),
    (
        "input: the power button reaches /dev/input/eventN",
        input::power_button_reaches_evdev,
    ),
    (
        "qcom: the PMICs report their revision",
        rtc::pmics_report_their_revision,
    ),
    ("qcom: the PMICs' functions bind", rtc::pmic_functions_bind),
    ("qcom: the QUP serial engines bind", qup::engines_bind),
    ("i2c: the fuel gauge answers", qup::fuel_gauge_answers),
    ("i2c: the touchscreen runs", qup::touchscreen_runs),
    (
        "power: the battery and the charger report",
        power::supplies_report,
    ),
    (
        "tty: the debug UART receives what it sends in loopback",
        qup::debug_uart_loops_back,
    ),
    (
        "usb: the configured gadget is on the controller",
        usb::the_gadget_is_on_the_controller,
    ),
    (
        "dma: the display and USB reach their memory through the SMMU",
        smmu::busy_devices_do_not_fault,
    ),
    (
        "dma: buffers read back, and come back zeroed",
        smmu::buffers_read_back_and_come_back_zeroed,
    ),
    (
        "dma: a long I2C read goes through the SMMU",
        smmu::a_long_i2c_read_goes_through_the_smmu,
    ),
    (
        "dma: the Bluetooth UART receives through the SMMU",
        smmu::the_bluetooth_uart_receives_by_dma,
    ),
    (
        "dma: an unmapped IO address faults and is recorded",
        smmu::an_unmapped_io_address_faults,
    ),
    (
        "ufs: QEMU's disk reads, writes and has its partitions",
        ufs::qemus_disk_reads_writes_and_has_partitions,
    ),
    (
        "ufs: a phone's disks are read-only and have their partitions",
        ufs::a_phones_disks_are_read_only_and_have_partitions,
    ),
    (
        "ufs: a phone's userdata takes writes only when opened",
        ufs::the_phones_userdata_takes_writes_when_opened,
    ),
    (
        "virtio: the entropy device gives random bytes, and is reset when unbound",
        virtio::the_entropy_device_gives_random_bytes,
    ),
    (
        "virtio-blk: BusyBox runs from a virtio disk",
        virtio_blk::busybox_runs_from_a_virtio_disk,
    ),
    (
        "pci: a function is reset by itself",
        pci::a_function_is_reset,
    ),
    (
        "nvme: BusyBox runs from an NVMe disk",
        virtio_blk::busybox_runs_from_an_nvme_disk,
    ),
    (
        "usb: a key on a USB keyboard reaches /dev/input/eventN",
        usb_host::a_key_reaches_evdev,
    ),
    (
        "usb: BusyBox runs from a USB stick",
        virtio_blk::busybox_runs_from_a_usb_stick,
    ),
    (
        "usb: a device is plugged in and pulled out",
        usb_host::a_mouse_comes_and_goes,
    ),
    ("pci: functions share an interrupt pin", pci::intx_is_shared),
    (
        "pci: one of those that share a pin leaves",
        pci::intx_sharer_leaves,
    ),
    (
        "blk: disks discard and zero ranges for programs",
        virtio_blk::disks_discard_and_zero,
    ),
    (
        "direct I/O: a device moves a program's pages",
        direct::a_device_moves_a_programs_pages,
    ),
    (
        "direct I/O: a mapping spans two of the IOMMU's tables",
        direct::a_mapping_spans_two_tables,
    ),
    (
        "linux: nobody reads what /dev/null gets",
        direct::nobody_reads_what_dev_null_gets,
    ),
    (
        "direct I/O: fork leaves a device's pages alone",
        direct::fork_leaves_a_devices_pages_alone,
    ),
    (
        "direct I/O: a program's disk reads and writes in place",
        direct::a_program_reads_and_writes_a_disk_in_place,
    ),
    (
        "init: root= takes a disk's name, not a boot loader's PARTUUID=",
        virtio_blk::root_names_only_a_disk,
    ),
    (
        "net: megabytes wait for a reader without a large block",
        net::a_reader_that_waits_costs_no_large_block,
    ),
    (
        "virtio-net: BusyBox's wget reaches the host",
        virtio_net::wget_reaches_the_host,
    ),
    (
        "virtio-net: the card takes receive modes and addresses",
        virtio_net::the_card_takes_receive_modes_and_addresses,
    ),
    (
        "virtio-net: a DHCP client gets an address",
        virtio_net::a_dhcp_client_gets_an_address,
    ),
    (
        "e1000e: BusyBox's wget reaches the host",
        e1000e::wget_reaches_the_host,
    ),
    (
        "e1000e: the interface goes down and up, and takes modes",
        e1000e::the_interface_goes_down_and_up,
    ),
    (
        "driver domains: a network driver that fails comes back",
        driver_domains::a_network_driver_that_fails_comes_back,
    ),
    (
        "driver domains: an e1000e driver that fails comes back",
        driver_domains::an_e1000e_driver_that_fails_comes_back,
    ),
    (
        "driver domains: a disk driver that fails loses nothing",
        driver_domains::a_disk_driver_that_fails_loses_nothing,
    ),
    (
        "driver domains: an NVMe driver that fails loses nothing",
        driver_domains::an_nvme_driver_that_fails_loses_nothing,
    ),
    (
        "driver domains: a disk driver may fail at any point",
        driver_domains::a_disk_driver_may_fail_at_any_point,
    ),
    (
        "driver domains: an NVMe driver may fail at any point",
        driver_domains::an_nvme_driver_may_fail_at_any_point,
    ),
    (
        "driver domains: a network driver may fail at any point",
        driver_domains::a_network_driver_may_fail_at_any_point,
    ),
    (
        "driver domains: an e1000e driver may fail at any point",
        driver_domains::an_e1000e_driver_may_fail_at_any_point,
    ),
    (
        "driver domains: a USB driver that fails brings its devices back",
        driver_domains::a_usb_driver_that_fails_brings_its_devices_back,
    ),
    (
        "driver domains: a USB driver may fail at any point",
        driver_domains::a_usb_driver_may_fail_at_any_point,
    ),
    (
        "driver domains: drivers that fail together come back",
        driver_domains::drivers_that_fail_together_come_back,
    ),
    (
        "driver domains: mistakes that only the device sees",
        driver_domains::mistakes_that_only_the_device_sees,
    ),
    (
        "driver domains: mistakes that only an NVMe disk sees",
        driver_domains::mistakes_that_only_an_nvme_disk_sees,
    ),
    (
        "phy: Linux's Asix driver links a PHY up, and firmware loads",
        phy::an_asix_phy_links_up_and_firmware_loads,
    ),
    (
        "rnull: BusyBox makes a disk through configfs",
        busybox::rnull_makes_a_disk_through_configfs,
    ),
    (
        "usb: BusyBox makes a gadget through configfs",
        busybox::a_usb_gadget_is_made_through_configfs,
    ),
    (
        "busybox: a disk reads through /dev/sda",
        busybox::a_disk_reads_through_dev_sda,
    ),
    (
        "thermal: a phone's sensors read its temperatures",
        thermal::a_phones_sensors_read_its_temperatures,
    ),
    (
        "cpufreq: a software driver's policy follows its governors",
        cpufreq::a_software_drivers_policy_follows_its_governors,
    ),
    (
        "cpufreq: a phone's clusters run faster at a higher frequency",
        cpufreq::a_phones_clusters_run_faster_at_a_higher_frequency,
    ),
];

/// Whether the `selftest=` option `wanted` picks the test called `name`: one
/// of its comma-separated parts is in the name, with `_` for a space.
fn picked(wanted: Option<&str>, name: &str) -> bool {
    wanted.is_none_or(|wanted| {
        wanted
            .split(',')
            .any(|part| name.contains(&part.replace('_', " ")))
    })
}

/// Tests that also set up what every later one relies on: the scheduler,
/// the memory policy, the executors of the futures, the drivers. They always
/// run.
const SETUP: [&str; 4] = [
    "scheduling policy registers",
    "memory policy registers",
    "executors start",
    "drivers: the built-in drivers start",
];

/// How a run went.
pub struct Outcome {
    pub failures: usize,
    /// Tests that ran.
    pub ran: usize,
    /// Tests there are.
    pub all: usize,
}

/// Run every test, or those `selftest=` on the command line picks.
pub fn run() -> Outcome {
    let wanted = crate::option("selftest=");
    let mut failures = 0;
    let mut ran = 0;
    for (name, test) in TESTS {
        if picked(wanted, name) {
            ran += 1;
        } else if !SETUP.contains(name) {
            continue;
        }
        match test() {
            Ok(()) => kprintln!("  ok    {}", name),
            Err(reason) => {
                failures += 1;
                kprintln!("  FAIL  {}: {}", name, reason);
            }
        }
    }
    Outcome {
        failures,
        ran,
        all: TESTS.len(),
    }
}

macro_rules! check {
    ($cond:expr, $($arg:tt)*) => {
        if !$cond {
            return Err(alloc::format!($($arg)*));
        }
    };
}

mod block;
mod busybox;
mod caps;
mod classes;
mod cores;
mod cpufreq;
#[cfg_attr(target_arch = "x86_64", path = "../../arch/x86/selftest/device.rs")]
#[cfg_attr(target_arch = "aarch64", path = "../../arch/arm64/selftest/device.rs")]
mod device;
mod direct;
mod domains;
mod driver;
mod driver_domains;
mod e1000e;
mod exchange;
mod fs;
mod futures;
mod i2c;
mod input;
mod interfaces;
mod ipc;
mod isolation;
mod keys;
mod linux;
mod memory;
mod net;
mod pci;
mod phy;
mod power;
mod qup;
mod rcu;
mod rfl;
mod rtc;
mod smmu;
mod supervision;
mod sync;
mod thermal;
mod tier1;
mod tier2;
mod timing;
mod tty;
mod ufs;
mod usb;
mod usb_host;
mod user;
mod virtio;
mod virtio_blk;
mod virtio_net;
mod waits;

fn boot_info() -> Result<(), String> {
    let info = boot::boot_info();
    check!(
        info.phys_map_base == PHYS_MAP_BASE,
        "direct map at {:#x}",
        info.phys_map_base
    );
    check!(
        info.kernel_virt_base >= KERNEL_BASE,
        "kernel at {:#x}",
        info.kernel_virt_base
    );
    let regions = boot::memory_regions();
    check!(!regions.is_empty(), "empty memory map");
    for pair in regions.windows(2) {
        check!(
            pair[0].end() <= pair[1].start,
            "memory map is not sorted and disjoint at {:#x}",
            pair[1].start
        );
    }
    Ok(())
}

fn breakpoint() -> Result<(), String> {
    let before = arch::trap::breakpoint_count();
    arch::breakpoint();
    let after = arch::trap::breakpoint_count();
    check!(after == before + 1, "handler ran {} times", after - before);
    Ok(())
}

fn heap_small() -> Result<(), String> {
    let mut boxes = Vec::new();
    for i in 0..2000u64 {
        boxes.push(Box::new(i * 3));
    }
    for (i, value) in boxes.iter().enumerate() {
        check!(**value == i as u64 * 3, "box {} holds {}", i, value);
    }
    // Free every other box, allocate again, and make sure nothing overlaps.
    let mut kept = Vec::new();
    for (i, value) in boxes.into_iter().enumerate() {
        if i % 2 == 0 {
            kept.push(value);
        }
    }
    let fresh: Vec<Box<u64>> = (0..1000u64).map(|i| Box::new(u64::MAX - i)).collect();
    for (i, value) in kept.iter().enumerate() {
        check!(**value == i as u64 * 6, "kept box {} was overwritten", i);
    }
    for (i, value) in fresh.iter().enumerate() {
        check!(**value == u64::MAX - i as u64, "fresh box {} is wrong", i);
    }
    Ok(())
}

fn heap_large() -> Result<(), String> {
    let before = frame::stats().free;
    {
        let mut block: Vec<u8> = Vec::with_capacity(3 * 1024 * 1024);
        block.resize(3 * 1024 * 1024, 0xA5);
        check!(
            block.iter().all(|&b| b == 0xA5),
            "large block lost its contents"
        );
        let during = frame::stats().free;
        check!(
            before - during >= 3 * 1024 * 1024 / PAGE_SIZE,
            "only {} frames were taken",
            before - during
        );
    }
    let after = frame::stats().free;
    check!(after == before, "{} frames leaked", before - after);
    Ok(())
}

fn heap_collections() -> Result<(), String> {
    let mut map = BTreeMap::new();
    for i in 0..5000u32 {
        map.insert(i.wrapping_mul(2_654_435_761), i);
    }
    check!(map.len() == 5000, "map has {} entries", map.len());
    for i in 0..5000u32 {
        check!(
            map.get(&i.wrapping_mul(2_654_435_761)) == Some(&i),
            "lost key {}",
            i
        );
    }
    let text: String = (0..100).map(|i| alloc::format!("{i},")).collect();
    check!(text.len() == 290, "string has length {}", text.len());
    Ok(())
}

fn address_space() -> Result<(), String> {
    // Code is executable and read-only.
    let code = address_space as *const () as usize;
    let Some(hit) = kspace::translate(code) else {
        return Err(alloc::format!("kernel text at {code:#x} is not mapped"));
    };
    check!(
        !hit.flags.contains(PteFlags::WRITABLE),
        "kernel text is writable"
    );
    check!(
        !hit.flags.contains(PteFlags::NO_EXECUTE),
        "kernel text is not executable"
    );
    check!(
        hit.size == PageSize::Size4K,
        "kernel text uses {:?} pages",
        hit.size
    );

    // Read-only data is neither writable nor executable.
    let rodata = TESTS.as_ptr() as usize;
    let Some(hit) = kspace::translate(rodata) else {
        return Err(alloc::format!("kernel rodata at {rodata:#x} is not mapped"));
    };
    check!(
        !hit.flags.contains(PteFlags::WRITABLE),
        "kernel rodata is writable"
    );
    check!(
        hit.flags.contains(PteFlags::NO_EXECUTE),
        "kernel rodata is executable"
    );

    // The heap lives in the direct map: writable, never executable, and the
    // translation is the fixed offset.
    let value = Box::new(0u64);
    let heap = &*value as *const u64 as usize;
    let Some(hit) = kspace::translate(heap) else {
        return Err(alloc::format!("heap address {heap:#x} is not mapped"));
    };
    check!(
        hit.flags.contains(PteFlags::WRITABLE),
        "heap is not writable"
    );
    check!(
        hit.flags.contains(PteFlags::NO_EXECUTE),
        "heap is executable"
    );
    check!(
        hit.paddr as u64 == heap as u64 - PHYS_MAP_BASE,
        "heap {:#x} maps to {:#x}",
        heap,
        hit.paddr
    );

    // The loader's identity mapping of low memory is gone.
    check!(
        kspace::translate(0x20_0000).is_none(),
        "low memory is still mapped"
    );
    Ok(())
}

fn clock() -> Result<(), String> {
    let start = time::now();
    let ticks = time::ticks();
    let mut previous = start;
    // Busy-wait 100 ms; the clock must never go backwards meanwhile.
    while time::now() - start < Duration::from_millis(100) {
        let now = time::now();
        check!(now >= previous, "clock went backwards");
        previous = now;
        core::hint::spin_loop();
    }
    // 100 ms is 25 ticks per CPU at 250 Hz. Emulated timing is loose, so
    // only require a sane order of magnitude.
    let elapsed = time::ticks() - ticks;
    check!(elapsed >= 5, "only {} timer ticks in 100 ms", elapsed);
    check!(elapsed <= 1000, "{} timer ticks in 100 ms", elapsed);
    Ok(())
}

/// A sink that registers late gets what was printed before, then what is
/// printed from there on, each once.
fn console_sinks() -> Result<(), String> {
    struct Keep(SpinLock<Option<String>>);
    impl console::ConsoleSink for Keep {
        fn write(&self, text: &str) {
            // Not from the panic path of a CPU that stopped in here.
            if let Some(mut kept) = self.0.try_lock()
                && let Some(kept) = kept.as_mut()
                && kept.capacity() - kept.len() >= text.len()
            {
                kept.push_str(text);
            }
        }
    }
    static KEEP: Keep = Keep(SpinLock::new(None));
    // Room for the whole log: a sink must not allocate.
    *KEEP.0.lock() = Some(String::with_capacity(96 * 1024));
    let before = "        (this line is from before the sink)";
    let after = "        (and this one from after it)";
    kprintln!("{before}");
    let added = console::add_sink(&KEEP);
    kprintln!("{after}");
    let kept = KEEP.0.lock().take().unwrap_or_default();
    check!(added, "there is no room for another sink");
    let found = |text: &str| kept.matches(text).count();
    check!(
        found(before) == 1 && found(after) == 1 && kept.find(before) < kept.find(after),
        "the sink got the lines {} and {} times",
        found(before),
        found(after)
    );
    Ok(())
}

fn cpus_online() -> Result<(), String> {
    let listed = cpu::present_count();
    check!(listed >= 1, "the firmware lists no CPU");
    check!(
        cpu::online_count() == listed,
        "{} of {} CPUs are online",
        cpu::online_count(),
        listed
    );
    check!(
        cpu::current_id() == 0,
        "the self-test runs on CPU {}",
        cpu::current_id()
    );
    Ok(())
}

/// Wait until `done` holds or `timeout` has passed, checking every
/// millisecond. The caller sleeps in between, so it does not compete for a
/// CPU with the tasks it is waiting for. Needs the scheduling policy.
fn wait_until(timeout: Duration, done: impl Fn() -> bool) -> bool {
    let start = time::now();
    while !done() {
        if time::now() - start > timeout {
            return false;
        }
        kestrel_sched::sleep(Duration::from_millis(1));
    }
    true
}

fn tasks_without_policy() -> Result<(), String> {
    let ran = Arc::new(AtomicBool::new(false));
    let flag = ran.clone();
    let Some(child) = Task::spawn("early", Box::new(()), move || {
        flag.store(true, Ordering::Release)
    }) else {
        return Err(String::from("out of memory"));
    };
    child.join();
    check!(ran.load(Ordering::Acquire), "the task did not run");
    check!(child.is_finished(), "the task is not finished after join");
    Ok(())
}

fn register_policy() -> Result<(), String> {
    check!(
        kestrel_sched::init(),
        "another policy was already registered"
    );
    check!(!kestrel_sched::init(), "the policy registered twice");
    Ok(())
}

fn tasks_join() -> Result<(), String> {
    const TASKS: usize = 32;
    let sum = Arc::new(AtomicUsize::new(0));
    let cpus_seen = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for i in 0..TASKS {
        let sum = sum.clone();
        let cpus_seen = cpus_seen.clone();
        let Some(task) = kestrel_sched::spawn("worker", move || {
            for _ in 0..100 {
                sum.fetch_add(i, Ordering::Relaxed);
                cpus_seen.fetch_or(1 << cpu::current_id(), Ordering::Relaxed);
                task::yield_now();
            }
        }) else {
            return Err(String::from("out of memory"));
        };
        tasks.push(task);
    }
    for task in &tasks {
        task.join();
    }
    let expected = 100 * (TASKS * (TASKS - 1) / 2);
    check!(
        sum.load(Ordering::Relaxed) == expected,
        "sum is {}",
        sum.load(Ordering::Relaxed)
    );
    let seen = cpus_seen.load(Ordering::Relaxed).count_ones() as usize;
    // Where free tasks go is the policy's business; it only has to use
    // more than one CPU when there is more than one.
    check!(
        seen >= cpu::online_count().min(2),
        "tasks ran on {} of {} CPUs",
        seen,
        cpu::online_count()
    );
    Ok(())
}

fn park_unpark() -> Result<(), String> {
    // A token set before `park` makes it return at once.
    Task::current().unpark();
    task::park();

    // Ping-pong: each side parks until the other has advanced the counter.
    const ROUNDS: usize = 200;
    let turn = Arc::new(AtomicUsize::new(0));
    let main = Task::current();
    let child_turn = turn.clone();
    let Some(child) = kestrel_sched::spawn("pong", move || {
        for round in 0..ROUNDS {
            while child_turn.load(Ordering::Acquire) != 2 * round + 1 {
                task::park();
            }
            child_turn.store(2 * round + 2, Ordering::Release);
            main.unpark();
        }
    }) else {
        return Err(String::from("out of memory"));
    };
    for round in 0..ROUNDS {
        turn.store(2 * round + 1, Ordering::Release);
        child.unpark();
        while turn.load(Ordering::Acquire) != 2 * round + 2 {
            task::park();
        }
    }
    child.join();
    check!(
        turn.load(Ordering::Acquire) == 2 * ROUNDS,
        "stopped at turn {}",
        turn.load(Ordering::Acquire)
    );
    Ok(())
}

fn preemption() -> Result<(), String> {
    // Two tasks per CPU that never yield. Each can only make progress if
    // the timer takes the CPU away from the other one.
    const PER_CPU: usize = 2;
    let cpus = cpu::online_count();
    let stop = Arc::new(AtomicBool::new(false));
    let wrong_cpu = Arc::new(AtomicBool::new(false));
    let mut spinners = Vec::new();
    for index in 0..cpus * PER_CPU {
        let target = index % cpus;
        let count = Arc::new(AtomicUsize::new(0));
        let (stop, wrong_cpu, counter) = (stop.clone(), wrong_cpu.clone(), count.clone());
        let Some(task) = kestrel_sched::spawn_on(target, "spinner", move || {
            while !stop.load(Ordering::Relaxed) {
                counter.fetch_add(1, Ordering::Relaxed);
                if cpu::current_id() != target {
                    wrong_cpu.store(true, Ordering::Relaxed);
                }
                core::hint::spin_loop();
            }
        }) else {
            return Err(String::from("out of memory"));
        };
        spinners.push((task, count));
    }

    let all_ran = wait_until(Duration::from_secs(10), || {
        spinners
            .iter()
            .all(|(_, count)| count.load(Ordering::Relaxed) > 1000)
    });
    stop.store(true, Ordering::Relaxed);
    for (task, _) in &spinners {
        task.join();
    }
    check!(
        all_ran,
        "some spinning task made no progress: it was never scheduled"
    );
    check!(
        !wrong_cpu.load(Ordering::Relaxed),
        "a pinned task ran on another CPU"
    );
    Ok(())
}
