fn main() {
    // open-absinthe links the qemu C library (via unicorn-engine) alongside any
    // zlib-linked crate in the graph (e.g. flate2 -> libz-sys). Both define a
    // global `crc32(uint32_t, const uint8_t*, unsigned int)` computing the
    // *same* standard reflected CRC-32 (poly 0xEDB88320, identical table) — a
    // benign same-name collision. Allow the linker to keep the first definition
    // instead of failing the final binary link on the duplicate symbol.
    //
    // Emitted from this (binary) crate's build script so it is applied to the
    // cider binary link directly, rather than relying on a library dependency's
    // build-script link-args propagating downstream.
    println!("cargo:rustc-link-arg=-Wl,--allow-multiple-definition");

    // qemu's atomic128.h uses 128-bit atomic builtins (__atomic_load_16 /
    // __atomic_store_16) that libatomic provides; link it so the final binary
    // resolves them (unicorn-engine-sys links unicorn/pthread/m but not atomic).
    println!("cargo:rustc-link-lib=atomic");
}
