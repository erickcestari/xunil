//! Turning the machine off, through ACPI.

use core::hint::spin_loop;
use core::time::Duration;

use crate::acpi;
use crate::arch::x86_64::port::Port;
use crate::time;

/// The chipset is in ACPI mode, and listens to the sleep bits.
const ACPI_MODE: u16 = 1 << 0;
const SLEEP_TYPE_SHIFT: u16 = 10;
const SLEEP_TYPE: u16 = 0b111 << SLEEP_TYPE_SHIFT;
const SLEEP_NOW: u16 = 1 << 13;

/// How long the chipset gets for each step.
const PATIENCE: Duration = Duration::from_secs(1);

/// Turns the machine off. Returns only if that failed, with the reason.
pub fn off() -> &'static str {
    let Some(power_off) = acpi::power_off() else {
        return "the firmware does not say how";
    };
    let control: Port<u16> = Port::new(power_off.control);

    // SAFETY: the firmware says that these are the power management ports.
    unsafe {
        if control.read() & ACPI_MODE == 0
            && let Some((port, value)) = power_off.enable
        {
            Port::<u8>::new(port).write(value);
            wait_until(|| control.read() & ACPI_MODE != 0);
        }
        sleep(control, power_off.sleep_type);
        if let Some((second, sleep_type)) = power_off.second {
            sleep(Port::new(second), sleep_type);
        }
    }
    wait_until(|| false);
    "the machine ignored it"
}

/// # Safety
/// `control` must be a PM1 control register.
unsafe fn sleep(control: Port<u16>, sleep_type: u8) {
    unsafe {
        let kept = control.read() & !SLEEP_TYPE;
        control.write(kept | u16::from(sleep_type) << SLEEP_TYPE_SHIFT | SLEEP_NOW);
    }
}

fn wait_until(done: impl Fn() -> bool) {
    let deadline = time::uptime() + PATIENCE;
    while !done() && time::uptime() < deadline {
        spin_loop();
    }
}
