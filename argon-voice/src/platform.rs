//! Android bootstrap for libwebrtc.
//!
//! libwebrtc's Android audio device module is half Java (`livekit.org.webrtc.*`,
//! shipped in `libwebrtc.jar`). Before any `PeerConnectionFactory` exists it has to
//! be handed a `JavaVM` and an application `Context`.
//!
//! Getting hold of those is the one genuinely awkward part of this binding, because
//! under .NET 10 / CoreCLR on Android a managed class cannot implement a Java
//! interface or subclass `Java.Lang.Object` — no Android Callable Wrapper is
//! generated — so the usual "write a small Java initialiser" trick is unavailable
//! in C#. Three routes are tried, in order:
//!
//! 1. **`argon_voice_android_init`, called from C#.** This is the supported path
//!    and what `LiveKitVoiceEngine` does. C# passes
//!    `JniEnvironment.EnvironmentPointer` and `Application.Context.Handle`, which is
//!    *calling into* Java — allowed — rather than implementing anything Java-side.
//! 2. **`JNI_OnLoad`.** Free when it happens, but it only runs when the library is
//!    loaded through `System.loadLibrary`. The CLR resolves `DllImport` with a plain
//!    `dlopen`, which does **not** invoke it, so do not count on this.
//! 3. **`JNI_GetCreatedJavaVMs` via `dlsym`, then
//!    `ActivityThread.currentApplication()`.** A last-ditch self-bootstrap for the
//!    case where (1) was forgotten. Both steps can legitimately fail on hardened
//!    images, hence the error code rather than a panic.
//!
//! Off Android every function here is a no-op, which is what keeps `cargo check` on
//! a dev box useful.

use std::ffi::c_void;

#[cfg(target_os = "android")]
mod imp {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;

    use jni::objects::JObject;
    use jni::JavaVM;

    use crate::ffi::{ARGON_VOICE_ERR_ARG, ARGON_VOICE_ERR_PLATFORM, ARGON_VOICE_OK};

    static JAVA_VM: OnceLock<JavaVM> = OnceLock::new();
    static CONTEXT_READY: AtomicBool = AtomicBool::new(false);

    /// Called by the runtime linker if — and only if — something loads this library
    /// through the Java class loader. Harmless when it never runs.
    ///
    /// # Safety
    /// Invoked by the JVM with a valid `JavaVM`.
    #[no_mangle]
    pub extern "system" fn JNI_OnLoad(vm: JavaVM, _reserved: *mut c_void) -> jni::sys::jint {
        livekit::webrtc::android::initialize_android(&vm);
        let _ = JAVA_VM.set(vm);
        jni::sys::JNI_VERSION_1_6
    }

    /// Attaches the calling thread to the JVM for the rest of its life.
    ///
    /// libwebrtc's Android audio device module is half Java, and the pass-through
    /// methods on it — `BuiltInAECIsAvailable` and friends — are called straight
    /// from whichever thread asks. A tokio worker is not a Java thread, so those
    /// calls abort the process with "a thread is making JNI calls without being
    /// attached" unless the thread has been attached first.
    ///
    /// Permanently rather than scoped: these threads live as long as the engine,
    /// and a scoped guard would detach on the way out of every call, which is both
    /// slower and invalidates any `JNIEnv` libwebrtc cached for the thread.
    pub fn attach_current_thread() {
        let Some(vm) = JAVA_VM.get() else {
            // No VM yet means nothing has handed us one; the ADM cannot exist
            // either, so there is nothing for this thread to call into.
            return;
        };

        if let Err(e) = vm.attach_current_thread_permanently() {
            log::error!("argon-voice: could not attach a runtime thread to the JVM: {e}");
        }
    }

    /// Route 3. Only reached when C# did not call `argon_voice_android_init`.
    pub fn ensure_initialized() -> i32 {
        if CONTEXT_READY.load(Ordering::Acquire) {
            return ARGON_VOICE_OK;
        }

        log::warn!(
            "argon-voice: argon_voice_android_init was not called; falling back to \
             self-bootstrap. Call it from the managed side instead."
        );

        let vm = match JAVA_VM.get() {
            Some(vm) => vm,
            None => match attach_existing_vm() {
                Some(vm) => vm,
                None => {
                    log::error!(
                        "argon-voice: no JavaVM available. Call argon_voice_android_init \
                         with JniEnvironment.EnvironmentPointer and Application.Context.Handle."
                    );
                    return ARGON_VOICE_ERR_PLATFORM;
                }
            },
        };

        match current_application(vm) {
            Ok(()) => {
                CONTEXT_READY.store(true, Ordering::Release);
                ARGON_VOICE_OK
            }
            Err(e) => {
                log::error!("argon-voice: could not resolve the Android Context: {e}");
                ARGON_VOICE_ERR_PLATFORM
            }
        }
    }

    /// Route 1: the explicit hand-off from C#.
    ///
    /// # Safety
    /// `jni_env` must be a valid `JNIEnv*` for the calling thread and `context` a
    /// valid `jobject` reference to an `android.content.Context`.
    pub unsafe fn init_with(jni_env: *mut c_void, context: *mut c_void) -> i32 {
        if jni_env.is_null() || context.is_null() {
            return ARGON_VOICE_ERR_ARG;
        }

        let vm = match java_vm_from_env(jni_env) {
            Some(vm) => vm,
            None => return ARGON_VOICE_ERR_PLATFORM,
        };

        // Borrowed, not owned: the reference belongs to the managed caller's frame,
        // so this must not be turned into an AutoLocal (which would delete it).
        let context = JObject::from_raw(context as jni::sys::jobject);
        let ok = livekit::webrtc::android::initialize_android_context(vm, &context);

        if ok {
            CONTEXT_READY.store(true, Ordering::Release);
            ARGON_VOICE_OK
        } else {
            log::error!("argon-voice: initialize_android_context rejected the Context");
            ARGON_VOICE_ERR_PLATFORM
        }
    }

    /// Returns the process JavaVM, deriving and caching it from `env` if
    /// `JNI_OnLoad` never ran.
    unsafe fn java_vm_from_env(jni_env: *mut c_void) -> Option<&'static JavaVM> {
        if let Some(vm) = JAVA_VM.get() {
            return Some(vm);
        }

        let env = match jni::JNIEnv::from_raw(jni_env as *mut jni::sys::JNIEnv) {
            Ok(env) => env,
            Err(e) => {
                log::error!("argon-voice: not a valid JNIEnv*: {e}");
                return None;
            }
        };

        let vm = match env.get_java_vm() {
            Ok(vm) => vm,
            Err(e) => {
                log::error!("argon-voice: JNIEnv has no JavaVM: {e}");
                return None;
            }
        };

        livekit::webrtc::android::initialize_android(&vm);
        let _ = JAVA_VM.set(vm);
        JAVA_VM.get()
    }

    /// Asks the runtime for the VM it already created. `JNI_GetCreatedJavaVMs` is
    /// resolved through `RTLD_DEFAULT` rather than linked, because it lives in
    /// libnativehelper/libart which an app is not allowed to `dlopen` directly.
    fn attach_existing_vm() -> Option<&'static JavaVM> {
        type GetCreatedJavaVms = unsafe extern "C" fn(
            *mut *mut jni::sys::JavaVM,
            jni::sys::jsize,
            *mut jni::sys::jsize,
        ) -> jni::sys::jint;

        extern "C" {
            fn dlsym(handle: *mut c_void, symbol: *const std::ffi::c_char) -> *mut c_void;
        }

        // Bionic defines RTLD_DEFAULT as 0 on LP64 and 0xffffffff on ILP32.
        #[cfg(target_pointer_width = "64")]
        const RTLD_DEFAULT: *mut c_void = std::ptr::null_mut();
        #[cfg(not(target_pointer_width = "64"))]
        const RTLD_DEFAULT: *mut c_void = usize::MAX as *mut c_void;

        let symbol = c"JNI_GetCreatedJavaVMs";
        let address = unsafe { dlsym(RTLD_DEFAULT, symbol.as_ptr()) };
        if address.is_null() {
            log::error!("argon-voice: JNI_GetCreatedJavaVMs is not reachable in this process");
            return None;
        }

        let get_vms: GetCreatedJavaVms = unsafe { std::mem::transmute(address) };

        let mut raw: *mut jni::sys::JavaVM = std::ptr::null_mut();
        let mut count: jni::sys::jsize = 0;
        let result = unsafe { get_vms(&mut raw, 1, &mut count) };
        if result != jni::sys::JNI_OK || count < 1 || raw.is_null() {
            log::error!("argon-voice: JNI_GetCreatedJavaVMs returned no VM (rc {result})");
            return None;
        }

        let vm = match unsafe { JavaVM::from_raw(raw) } {
            Ok(vm) => vm,
            Err(e) => {
                log::error!("argon-voice: JavaVM::from_raw failed: {e}");
                return None;
            }
        };

        livekit::webrtc::android::initialize_android(&vm);
        let _ = JAVA_VM.set(vm);
        JAVA_VM.get()
    }

    /// `ActivityThread.currentApplication()` — the standard way to reach the
    /// process-wide `Context` from native code with no Java glue of our own.
    fn current_application(vm: &JavaVM) -> Result<(), jni::errors::Error> {
        let mut env = vm.attach_current_thread()?;
        // A natively attached thread gets the boot class loader, which is enough
        // for framework classes like this one (it would not be for app classes).
        let activity_thread = env.find_class("android/app/ActivityThread")?;
        let application = env
            .call_static_method(
                activity_thread,
                "currentApplication",
                "()Landroid/app/Application;",
                &[],
            )?
            .l()?;

        if application.is_null() {
            return Err(jni::errors::Error::NullPtr("ActivityThread.currentApplication()"));
        }

        if !livekit::webrtc::android::initialize_android_context(vm, &application) {
            return Err(jni::errors::Error::NullPtr("initialize_android_context returned false"));
        }
        Ok(())
    }
}

#[cfg(not(target_os = "android"))]
mod imp {
    use std::ffi::c_void;

    use crate::ffi::ARGON_VOICE_OK;

    pub fn ensure_initialized() -> i32 {
        ARGON_VOICE_OK
    }

    pub fn attach_current_thread() {}

    /// # Safety
    /// Trivially safe: both arguments are ignored off Android.
    pub unsafe fn init_with(_jni_env: *mut c_void, _context: *mut c_void) -> i32 {
        ARGON_VOICE_OK
    }
}

/// Binds libwebrtc to the JVM + application Context if that has not happened yet.
/// Idempotent. Returns `ARGON_VOICE_OK` or `ARGON_VOICE_ERR_PLATFORM`.
pub fn ensure_initialized() -> i32 {
    imp::ensure_initialized()
}

/// # Safety
/// See [`crate::ffi::argon_voice_android_init`].
pub unsafe fn init_with(jni_env: *mut c_void, context: *mut c_void) -> i32 {
    imp::init_with(jni_env, context)
}

/// Attaches the calling thread to the JVM for its lifetime. A no-op off Android.
/// Every runtime thread that can reach the audio device module has to do this.
pub fn attach_current_thread() {
    imp::attach_current_thread();
}
