#![no_std]
#![no_main]

use core::panic::PanicInfo;

#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    core::hint::black_box(no_allocator_codec::exercise_allocator_free_codecs());
    loop {
        core::hint::spin_loop();
    }
}
