//! Two jobs: generate the C# P/Invoke layer, and re-export libwebrtc's JNI symbols.
//!
//! # C# bindings
//!
//! csbindgen turns `src/ffi.rs` into `../csharp/ArgonVoiceNative.g.cs`. That file is
//! committed so the MAUI project builds without a Rust toolchain present. Re-run
//! `cargo check -p argon-voice` after touching the ABI and commit the diff.
//!
//! # JNI symbols (Android)
//!
//! libwebrtc's Android audio device module is half Java, and those Java classes bind
//! their `native` methods by name against the loaded `.so`. `webrtc-sys`'s own
//! build script forces those symbols in and exports them — but it emits
//! `cargo:rustc-link-arg`, which Cargo applies **only to the package that emitted
//! it**. `webrtc-sys` is an rlib, so it never links anything, and the arguments are
//! silently dropped by the time our cdylib is produced.
//!
//! The observable damage: `llvm-nm -D` shows zero `Java_livekit_org_webrtc_*`
//! symbols in the `.so`, because rustc's own cdylib version script (`{ global:
//! <#[no_mangle] symbols>; local: *; }`) hides everything it does not know about.
//! At runtime that is an `UnsatisfiedLinkError` the first time the ADM is
//! constructed — a room that connects and carries no audio.
//!
//! Calling `configure_jni_symbols()` here re-emits the same `--undefined=` and
//! `--version-script=` arguments from *this* package, where they do reach the link.

fn main() {
    println!("cargo:rerun-if-changed=src/ffi.rs");
    println!("cargo:rerun-if-changed=build.rs");

    generate_csharp();
    keep_jni_symbols();
}

fn generate_csharp() {
    let out = std::path::Path::new("../csharp/ArgonVoiceNative.g.cs");
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let result = csbindgen::Builder::default()
        .input_extern_file("src/ffi.rs")
        // DllImport name. Android resolves "argon_voice" to libargon_voice.so.
        .csharp_dll_name("argon_voice")
        .csharp_namespace("Argon.Mobile.Voice.Interop")
        .csharp_class_name("ArgonVoiceNative")
        .csharp_class_accessibility("internal")
        // Emits `delegate* unmanaged[Cdecl]<...>` for the callback typedefs, which
        // is what [UnmanagedCallersOnly] statics plug into. Without it csbindgen
        // emits managed delegates, which would need GC pinning per call.
        .csharp_use_function_pointer(true)
        .csharp_entry_point_prefix("")
        .generate_csharp_file(out);

    if let Err(e) = result {
        // Do not fail the whole build over codegen: on CI the .so matters more than
        // regenerating a file that is already committed.
        println!("cargo:warning=csbindgen failed to generate C# bindings: {e}");
    }
}

fn keep_jni_symbols() {
    // NOTE: `#[cfg(target_os = ...)]` would be wrong here — a build script is
    // compiled for the *host*. The target platform is only visible through
    // CARGO_CFG_TARGET_OS at run time.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("android") {
        return;
    }

    // Verify with:
    //   llvm-nm -D --defined-only libargon_voice.so | grep Java_livekit_org_webrtc
    // It must not be empty.
    if let Err(e) = webrtc_sys_build::configure_jni_symbols() {
        println!(
            "cargo:warning=could not export libwebrtc JNI symbols ({e}). The Android \
             audio device module will fail to bind its native methods."
        );
    }
}
