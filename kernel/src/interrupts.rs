use crate::gdt;
use crate::hlt_loop;
use crate::println;
use crate::scheduler;
use lazy_static::lazy_static;
use pic8259::ChainedPics;
use spin::{self, Mutex};
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};

const PIT_BASE_FREQUENCY: u32 = 1_193_182;
pub const TIMER_FREQUENCY_HZ: u32 = 100;

static TICKS: Mutex<u64> = Mutex::new(0);

// まだヒープが存在しないため、IDT は静的変数として定義する
lazy_static! {
    static ref IDT: InterruptDescriptorTable = {
        let mut idt = InterruptDescriptorTable::new();
        idt.breakpoint.set_handler_fn(breakpoint_handler);
        unsafe {
            idt.double_fault
                .set_handler_fn(double_fault_handler)
                .set_stack_index(gdt::DOUBLE_FAULT_IST_INDEX)
        };
        idt[InterruptIndex::Timer.as_u8()].set_handler_fn(timer_interrupt_handler);
        idt[InterruptIndex::Keyboard.as_u8()].set_handler_fn(keyboard_interrupt_handler);
        idt[InterruptIndex::Serial.as_u8()].set_handler_fn(serial_interrupt_handler);
        idt.page_fault.set_handler_fn(page_fault_handler);

        idt
    };
}
pub fn init_idt() {
    IDT.load();
}

pub fn init_pit_timer(frequency_hz: u32) {
    use x86_64::instructions::port::Port;

    assert!(frequency_hz > 0);

    let divisor = PIT_BASE_FREQUENCY / frequency_hz;
    assert!(divisor > 0);
    assert!(divisor <= u16::MAX as u32);

    let mut command_port = Port::new(0x43);
    let mut data_port = Port::new(0x40);
    unsafe {
        command_port.write(0x36u8);
        data_port.write((divisor & 0xFF) as u8);
        data_port.write((divisor >> 8) as u8);
    }
}

fn countup_ticks() {
    let mut ticks = TICKS.lock();
    *ticks += 1;
}

pub fn get_ticks() -> u64 {
    x86_64::instructions::interrupts::without_interrupts(|| *TICKS.lock())
}

/// ブレークポイント例外ハンドラ
extern "x86-interrupt" fn breakpoint_handler(stack_frame: InterruptStackFrame) {
    println!("EXCEPTION: BREAKPOINT\n{:#?}", stack_frame);
}

/// ダブルフォルト例外ハンドラ
extern "x86-interrupt" fn double_fault_handler(
    stack_frame: InterruptStackFrame,
    _error_code: u64,
) -> ! {
    panic!("EXCEPTION: DOUBLE FAULT\n{:#?}", stack_frame);
}

/// ページフォルトハンドラ
extern "x86-interrupt" fn page_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: PageFaultErrorCode,
) {
    use x86_64::registers::control::Cr2;

    println!("EXCEPTION: PAGE FAULT");
    println!("Accessed Address: {:?}", Cr2::read());
    println!("Error Code: {:?}", error_code);
    println!("{:#?}", stack_frame);
    hlt_loop();
}

/// タイマ割り込みハンドラ
extern "x86-interrupt" fn timer_interrupt_handler(stack_frame: InterruptStackFrame) {
    unsafe {
        PICS.lock()
            .notify_end_of_interrupt(InterruptIndex::Timer.as_u8());
    }

    // TICKS をカウントアップ
    countup_ticks();

    let from_user = stack_frame.code_segment.0 & 0b11 == 3;

    #[cfg(feature = "debug_mode")]
    {
        // CS の下位2ビットが CPL（現在の特権レベル）
        let cpl = stack_frame.code_segment.0 & 0b11;

        if cpl == 3 {
            let cpu = crate::cpu::CPU.lock();
            crate::debug!(
                "Ring 3 confirmed! tid={:?} pid={:?} rip={:#x}",
                cpu.current_tid(),
                cpu.current_pid(),
                stack_frame.instruction_pointer
            );
        }
    }

    let killed = from_user
        && crate::cpu::CPU
            .lock()
            .current_process()
            .is_some_and(|process| process.killed);
    if killed {
        crate::thread::uprocess::syscalls::exit_from_interrupt();
    }

    unsafe {
        if scheduler::SCHEDULER_STARTED {
            scheduler::yield_from_context();
        }
    }
}

/// キーボード割り込みハンドラ
extern "x86-interrupt" fn keyboard_interrupt_handler(_stack_frame: InterruptStackFrame) {
    use x86_64::instructions::port::Port;

    let mut port = Port::new(0x60);
    let scancode: u8 = unsafe { port.read() };
    crate::task::keyboard::add_scancode(scancode);

    unsafe {
        PICS.lock()
            .notify_end_of_interrupt(InterruptIndex::Keyboard.as_u8());
    }
}

/// シリアル割り込みハンドラ
extern "x86-interrupt" fn serial_interrupt_handler(_stack_frame: InterruptStackFrame) {
    use x86_64::instructions::port::Port;

    let mut port = Port::new(0x3F8);
    let byte: u8 = unsafe { port.read() };

    // キーボードタスクに渡す
    crate::task::serial_input::add_byte(byte);

    unsafe {
        PICS.lock()
            .notify_end_of_interrupt(InterruptIndex::Serial.as_u8());
    }
}

// 割り込み
pub const PIC_1_OFFSET: u8 = 32;
pub const PIC_2_OFFSET: u8 = PIC_1_OFFSET + 8;
// PIC の offset は 32 ~ 47 にマップ
pub static PICS: spin::Mutex<ChainedPics> =
    spin::Mutex::new(unsafe { ChainedPics::new(PIC_1_OFFSET, PIC_2_OFFSET) });

#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub enum InterruptIndex {
    Timer = PIC_1_OFFSET,
    Keyboard,
    Serial = PIC_1_OFFSET + 4, // COM1, IRQ4
}
impl InterruptIndex {
    fn as_u8(self) -> u8 {
        self as u8
    }
}

#[test_case]
fn test_breakpoint_exception() {
    // invoke a breakpoint exception
    x86_64::instructions::interrupts::int3();
}

#[test_case]
fn check_interrupt_indexes() {
    assert_eq!(usize::from(InterruptIndex::Timer.as_u8()), 32);
    assert_eq!(usize::from(InterruptIndex::Keyboard.as_u8()), 33);
}
