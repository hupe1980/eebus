//! The protocol core on a Cortex-M4F, under QEMU.
//!
//! `cargo run --release` in this directory builds the crate with no default features for
//! `thumbv7em-none-eabihf` and runs it on an emulated ARM MPS2 AN386 board. Every check
//! prints one line; any failure, panic or exceeded budget exits non-zero.
//!
//! What it measures that the host cannot: the peak stack of the codec on a 32-bit
//! controller, against a datagram nested as deeply as the parser allows — the worry is a
//! recursion an 8 MiB host stack never notices.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;

use cortex_m_rt::entry;
use cortex_m_semihosting::{debug, hprintln};
use eebus::model::{self, DeviceType, EntityType, FeatureType, Function, Role};
use eebus::ship::{self, ShipMessage};
use eebus::spine::{Engine, LocalDevice, LocalEntity, LocalFeature, Operations};

include!(concat!(env!("OUT_DIR"), "/fixtures.rs"));

/// The budgets a change has to fit, in bytes (005-embedded-test-run/SR-044). A change that
/// needs more raises the number here, in review, on purpose.
const FLASH_BUDGET: usize = 1_700_000;
const STATIC_RAM_BUDGET: usize = 1_024;
const HEAP_BUDGET: usize = 72 * 1024;
const STACK_BUDGET: usize = 8 * 1024;

/// The heap the firmware gets. Generous: the budget above is what is held.
const HEAP_SIZE: usize = 256 * 1024;

/// Far deeper than any schema type nests, and than the parser's 128-level limit for typed
/// content: unknown content at this depth must be skipped without recursion.
const DEEP: usize = 10_000;

#[global_allocator]
static ALLOCATOR: Peak = Peak::new();

#[entry]
fn main() -> ! {
    ALLOCATOR.init();
    let stack = Stack::paint();
    let mut failed = 0usize;
    let mut check = |name: &str, ok: bool| {
        hprintln!("{} {}", if ok { "ok  " } else { "FAIL" }, name);
        failed += usize::from(!ok);
    };

    // The specification's own example datagrams: decode, encode, decode again.
    let mut decoded = Vec::new();
    for (name, bytes) in FIXTURES {
        let ok = model::from_json_slice(bytes).is_ok_and(|first| {
            let again = model::to_json_vec(&first).and_then(|b| model::from_json_slice(&b));
            let same = again.is_ok_and(|again| again == first);
            decoded.push(first);
            same
        });
        check(name, ok);
    }

    // Through an engine, as a device receives them. A refusal is an answer, not a failure.
    let mut engine = heat_pump();
    for datagram in &decoded {
        engine.handle_datagram(datagram, Duration::from_secs(1));
        while engine.poll_transmit().is_some() {}
        while engine.poll_event().is_some() {}
    }
    check("engine took every example datagram without a fault", true);

    // The SHIP data frame a datagram actually arrives in, its payload held as text
    // (005-embedded-test-run/SR-043).
    let framed = decoded
        .first()
        .and_then(|d| ship::spine_message(d).ok())
        .and_then(|m| m.encode().ok());
    let unwrapped = framed
        .as_deref()
        .and_then(|f| ShipMessage::decode(f).ok())
        .and_then(|m| match m {
            ShipMessage::Data(data) => ship::spine_datagram(&data).ok().flatten(),
            _ => None,
        });
    check("ship data frame", unwrapped.as_ref() == decoded.first());

    // The heap ordinary traffic needs; the deep inputs below are tens of kilobytes of test
    // data themselves, so they are held to the stack budget, which is what they are about.
    let heap = ALLOCATOR.peak();

    // Nesting no schema type has, in an unknown element, on both paths a peer can reach:
    // skipped, not recursed into (005-embedded-test-run/SR-042).
    check(
        "unknown content 10000 deep, direct",
        model::from_json_slice(&nested_datagram(DEEP)).is_ok(),
    );
    let deep = ShipMessage::decode(&nested_frame(DEEP))
        .ok()
        .and_then(|m| match m {
            ShipMessage::Data(data) => ship::spine_datagram(&data).ok().flatten(),
            _ => None,
        });
    check(
        "unknown content 10000 deep, in a SHIP frame",
        deep.is_some(),
    );

    // The numbers, and the budgets that hold them.
    let flash = memory::flash();
    let ram = memory::static_ram() - HEAP_SIZE;
    let stack = stack.high_water();
    hprintln!(
        "flash {} B, static RAM {} B (+ {} B heap arena), peak heap {} B (ordinary traffic), peak stack {} B",
        flash,
        ram,
        HEAP_SIZE,
        heap,
        stack
    );
    for (name, used, budget) in [
        ("flash", flash, FLASH_BUDGET),
        ("static RAM", ram, STATIC_RAM_BUDGET),
        ("heap", heap, HEAP_BUDGET),
        ("stack", stack, STACK_BUDGET),
    ] {
        check(
            &alloc::format!("{name} within budget ({used} of {budget} B)"),
            used <= budget,
        );
    }

    if failed == 0 {
        hprintln!("all checks passed");
        debug::exit(debug::EXIT_SUCCESS);
    } else {
        hprintln!("{} check(s) failed", failed);
        debug::exit(debug::EXIT_FAILURE);
    }
    loop {
        cortex_m::asm::wfi();
    }
}

/// A datagram whose payload carries an unknown element nested `depth` arrays deep. Unknown
/// elements are skipped, not rejected (`TC_SPINE_COMP_003`), so skipping is what recurses.
fn nested_datagram(depth: usize) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(br#"{"datagram":[{"header":[{"specificationVersion":"1.3.0"}]},{"payload":[{"cmd":[[{"unknown":"#);
    out.extend(core::iter::repeat_n(b'[', depth));
    out.extend(core::iter::repeat_n(b']', depth));
    out.extend_from_slice(b"}]]}]}]}");
    out
}

/// The same, inside a SHIP data frame, where the payload is first parsed as any JSON.
fn nested_frame(depth: usize) -> Vec<u8> {
    let mut out = Vec::from(*br#"{"data":[{"header":[{"protocolId":"ee1.0"}]},{"payload":"#);
    out.insert(0, 2);
    out.extend(nested_datagram(depth));
    out.extend_from_slice(b"}]}");
    out
}

fn heat_pump() -> Engine {
    let mut device =
        LocalDevice::new("i:67890", "HeatPump-1", DeviceType::HeatGenerationSystem).unwrap();
    device
        .add_entity(
            LocalEntity::new([1], EntityType::HeatPumpAppliance)
                .with_feature(
                    LocalFeature::new(1, FeatureType::LoadControl, Role::Server)
                        .with_function(
                            Function::LoadControlLimitDescriptionListData,
                            Operations::read(),
                        )
                        .with_function(
                            Function::LoadControlLimitListData,
                            Operations::read_write(),
                        ),
                )
                .with_feature(
                    LocalFeature::new(2, FeatureType::DeviceClassification, Role::Server)
                        .with_function(
                            Function::DeviceClassificationManufacturerData,
                            Operations::read(),
                        ),
                ),
        )
        .unwrap();
    Engine::new(device)
}

/// The heap, and the most of it ever in use.
struct Peak {
    heap: embedded_alloc::LlffHeap,
    used: AtomicUsize,
    peak: AtomicUsize,
}

impl Peak {
    const fn new() -> Self {
        Self {
            heap: embedded_alloc::LlffHeap::empty(),
            used: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        }
    }

    fn init(&self) {
        static mut ARENA: [MaybeUninit<u8>; HEAP_SIZE] = [MaybeUninit::uninit(); HEAP_SIZE];
        // SAFETY: called once, first thing in `main`, before anything allocates; the arena
        // is used by nothing else.
        unsafe { self.heap.init(&raw mut ARENA as usize, HEAP_SIZE) }
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }
}

// SAFETY: delegates to `LlffHeap`; the counters only observe.
unsafe impl GlobalAlloc for Peak {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { self.heap.alloc(layout) };
        if !ptr.is_null() {
            let used = self.used.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            self.peak.fetch_max(used, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        self.used.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { self.heap.dealloc(ptr, layout) }
    }
}

/// The stack's high-water mark, by painting the unused stack and seeing how much of the
/// paint is gone at the end.
struct Stack {
    bottom: usize,
}

const PAINT: u32 = 0xDEAD_BEEF;

impl Stack {
    fn paint() -> Self {
        let bottom = memory::stack_bottom();
        // Leave the frames already on the stack alone.
        let below_sp = cortex_m::register::msp::read() as usize - 256;
        let mut word = bottom;
        while word < below_sp {
            // SAFETY: between the end of `.bss` and below the live stack: memory nothing
            // else owns at this point.
            unsafe { (word as *mut u32).write_volatile(PAINT) };
            word += 4;
        }
        Self { bottom }
    }

    fn high_water(&self) -> usize {
        let top = memory::stack_top();
        let mut word = self.bottom;
        // SAFETY: the same region `paint` wrote, read back.
        while word < top && unsafe { (word as *const u32).read_volatile() } == PAINT {
            word += 4;
        }
        top - word
    }
}

/// What the linker placed where (`cortex-m-rt`'s symbols).
mod memory {
    unsafe extern "C" {
        static __sidata: u32;
        static __sdata: u32;
        static __edata: u32;
        static __ebss: u32;
        static _stack_start: u32;
    }

    fn at(symbol: &u32) -> usize {
        core::ptr::from_ref(symbol) as usize
    }

    /// Code and read-only data, plus the initial values of `.data` copied from flash.
    pub fn flash() -> usize {
        // SAFETY: linker symbols; only their addresses are taken.
        unsafe { at(&__sidata) + (at(&__edata) - at(&__sdata)) }
    }

    /// `.data` and `.bss`, the heap arena included.
    pub fn static_ram() -> usize {
        // SAFETY: as above.
        unsafe { at(&__ebss) - at(&__sdata) }
    }

    pub fn stack_bottom() -> usize {
        // SAFETY: as above.
        (unsafe { at(&__ebss) } + 3) & !3
    }

    pub fn stack_top() -> usize {
        // SAFETY: as above.
        unsafe { at(&_stack_start) }
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    // An exhausted heap arrives here too, as "memory allocation of N bytes failed".
    hprintln!("FAIL panic: {}", info);
    debug::exit(debug::EXIT_FAILURE);
    loop {
        cortex_m::asm::wfi();
    }
}

#[cortex_m_rt::exception]
unsafe fn HardFault(frame: &cortex_m_rt::ExceptionFrame) -> ! {
    hprintln!(
        "FAIL hard fault at {:#010x} (a stack overflow lands here)",
        frame.pc()
    );
    debug::exit(debug::EXIT_FAILURE);
    loop {
        cortex_m::asm::wfi();
    }
}
