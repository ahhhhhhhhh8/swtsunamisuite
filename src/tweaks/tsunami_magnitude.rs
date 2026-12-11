use std::{
    ptr::{copy_nonoverlapping, write_volatile},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::Context;
use atomic_float::AtomicF32;
use memory_rs::{
    generate_aob_pattern,
    internal::injections::{Inject, Injection},
};
use winapi::{
    ctypes::c_void,
    um::{
        memoryapi::VirtualAlloc,
        winnt::{MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE},
    },
};

use super::{Defaults, MemoryRegionExt, Tweak, TweakConfig};

// Off by default (opt-in). Vanilla is "off".
const ENABLED_DEFAULTS: Defaults<bool> = Defaults::new(false, false);
// Vanilla magnitude is used as-is, i.e. a factor of 1.0.
const FACTOR_DEFAULTS: Defaults<f32> = Defaults::new(5.0, 1.0);
const FACTOR_MIN: f32 = 0.1;
const FACTOR_MAX: f32 = 50.0;

// Vanilla ramp speed is used as-is too. The ramp rate is tiny (vanilla is about 1/1800 per
// tick, i.e. a tsunami takes well over a minute of real time to reach full height), so at
// default settings a short look in-game may not show much height change yet even with the
// magnitude multiplier on — this is here mainly so that effect is fast enough to actually see.
const RAMP_DEFAULTS: Defaults<f32> = Defaults::new(20.0, 1.0);
const RAMP_MIN: f32 = 0.1;
const RAMP_MAX: f32 = 50.0;

// `server.spawnTsunami(transform, magnitude)` is the game's own Lua-addon API for starting a
// tsunami (its name string, and the engine function it calls, were found by tracing the
// addon-API documentation embedded in the game). Its native implementation converts the
// Lua "magnitude" argument to a float in XMM3 and passes it straight into the engine's
// "start tsunami" call. We don't know everything that can trigger a tsunami in the base
// game, but anything that reaches a tsunami through this Lua entry point — including
// mission/campaign scripts — passes through this exact code.
//
// This multiplies that XMM3 value by a live, adjustable factor right before it's used,
// stored in a small block we allocate and can update from the slider at any time.
const BLOCK_SIZE: usize = 0x1000;
const FACTOR_OFS: usize = 0x00; // f32 magnitude multiplier, written live from the UI
const RAMP_OFS: usize = 0x08;   // f32 ramp-rate-per-tick, written live from the UI
const STUB_OFS: usize = 0x10;   // stub that multiplies the spawn magnitude
const SCALE_FACTOR_OFS: usize = 0x30; // f32 multiplier for the ramp's target/scale
const STUB2_OFS: usize = 0x40;        // stub that multiplies the ramp's target/scale

// Replaces `mov rcx,[rdi+8] ; mov rax,[rcx]` (7 bytes) with a stub that does the same two
// loads, multiplies XMM3 (the magnitude) by our factor, then resumes.
const ORIG: [u8; 7] = [0x48, 0x8B, 0x4F, 0x08, 0x48, 0x8B, 0x01];

fn build_stub(stub_addr: usize, factor_addr: usize, return_to: usize) -> Vec<u8> {
    let mut code = Vec::with_capacity(20);
    code.extend_from_slice(&ORIG); // mov rcx,[rdi+8] ; mov rax,[rcx]
    // mulss xmm3,[rip+d]
    code.extend_from_slice(&[0xF3, 0x0F, 0x59, 0x1D]);
    let disp = i32::try_from(factor_addr as isize - (stub_addr + code.len() + 4) as isize)
        .expect("factor constant is out of rel32 range");
    code.extend_from_slice(&disp.to_le_bytes());
    // jmp <return_to>
    let jmp_end = stub_addr + code.len() + 5;
    let rel = i32::try_from(return_to as isize - jmp_end as isize)
        .expect("return address is out of rel32 range");
    code.push(0xE9);
    code.extend_from_slice(&rel.to_le_bytes());
    code
}

/// The ramp code clamps the growing magnitude to the tsunami's `scale` field:
/// `magnitude = min(scale, magnitude + ramp_rate)`. Vanilla initialises that field
/// to 1.0 when a tsunami is spawned, so multiplying only the incoming magnitude
/// at spawn does nothing visible - the next tick clamps it straight back to 1.0.
/// This stub multiplies the `scale` value the ramp code loads by the same factor,
/// so the cap grows together with the magnitude.
fn build_scale_stub(stub_addr: usize, factor_addr: usize, return_to: usize) -> Vec<u8> {
    let mut code = Vec::with_capacity(21);
    code.extend_from_slice(&[
        0xF3, 0x0F, 0x10, 0x89, 0xC8, 0x3B, 0x0B, 0x00, // MOVSS XMM1,[RCX+0xb3bc8] (original)
        0xF3, 0x0F, 0x59, 0x0D, // MULSS XMM1,[rip+d]
    ]);
    let disp = i32::try_from(factor_addr as isize - (stub_addr + code.len() + 4) as isize)
        .expect("scale factor is out of rel32 range");
    code.extend_from_slice(&disp.to_le_bytes());
    let jmp_end = stub_addr + code.len() + 5;
    let rel = i32::try_from(return_to as isize - jmp_end as isize)
        .expect("return address is out of rel32 range");
    code.push(0xE9);
    code.extend_from_slice(&rel.to_le_bytes());
    code
}

/// Allocate one RWX page within `rel32` reach (+-2GB) of `hint`.
///
/// # Safety
/// Calls `VirtualAlloc`; the returned memory is never freed (a game thread could still be
/// inside the stub at the moment this tweak is ejected, so leaking one page is the
/// crash-proof choice, matching the other tweaks that allocate their own code caves).
unsafe fn alloc_near(hint: usize) -> anyhow::Result<usize> {
    const GRANULARITY: usize = 0x1_0000;
    const REACH: usize = 0x7000_0000;

    let base = hint & !(GRANULARITY - 1);
    for i in 1..=(REACH / GRANULARITY) {
        let delta = i * GRANULARITY;
        for cand in [base.wrapping_add(delta), base.wrapping_sub(delta)] {
            if cand < GRANULARITY {
                continue;
            }
            let p = VirtualAlloc(
                cand as *mut c_void,
                BLOCK_SIZE,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_EXECUTE_READWRITE,
            );
            if !p.is_null() {
                return Ok(p as usize);
            }
        }
    }
    anyhow::bail!("couldn't allocate executable memory near the game's code")
}

static ENABLED: AtomicBool = AtomicBool::new(false);
// Last slider values, so turning the toggle back on restores the chosen settings.
static MAG_FACTOR: AtomicF32 = AtomicF32::new(FACTOR_DEFAULTS.default);
static RAMP_FACTOR: AtomicF32 = AtomicF32::new(RAMP_DEFAULTS.default);
static ORIGINAL_RAMP: AtomicF32 = AtomicF32::new(0.0);
static FACTOR_ADDR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SCALE_FACTOR_ADDR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static RAMP_ADDR: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Write the live values used by the injected stubs. With the toggle off the stubs
/// (and the ramp redirect) are effectively vanilla: magnitude/scale factors 1.0 and
/// the game's original ramp rate. `add_setting()` calls `set(default)` at load, so
/// this must not apply the non-vanilla defaults until the toggle is actually on.
fn apply_settings() {
    let factor_addr = FACTOR_ADDR.load(Ordering::Relaxed);
    let scale_factor_addr = SCALE_FACTOR_ADDR.load(Ordering::Relaxed);
    let ramp_addr = RAMP_ADDR.load(Ordering::Relaxed);
    if factor_addr == 0 || scale_factor_addr == 0 || ramp_addr == 0 {
        return; // ramp site not discovered yet (settings register during Tweak::new)
    }
    let enabled = ENABLED.load(Ordering::Relaxed);
    let mag = if enabled { MAG_FACTOR.load(Ordering::Relaxed) } else { 1.0 };
    let ramp = if enabled {
        ORIGINAL_RAMP.load(Ordering::Relaxed) * RAMP_FACTOR.load(Ordering::Relaxed)
    } else {
        ORIGINAL_RAMP.load(Ordering::Relaxed)
    };
    unsafe {
        write_volatile(factor_addr as *mut f32, mag);
        write_volatile(scale_factor_addr as *mut f32, mag);
        write_volatile(ramp_addr as *mut f32, ramp);
    }
}

pub struct TsunamiMagnitudeTweak {
    // Kept alive for the tweak's lifetime: `Injection` restores its original bytes when
    // dropped. The ramp redirect and scale stub stay installed, but with the toggle off
    // they use vanilla values (see `apply_settings`).
    _ramp_injection: Injection,
    _scale_injection: Injection,
}

impl TweakConfig for TsunamiMagnitudeTweak {
    const CONFIG_ID: &'static str = "tsunami_magnitude_tweak";
}

impl Tweak for TsunamiMagnitudeTweak {
    fn new(builder: &mut super::TweakBuilder) -> anyhow::Result<Self>
    where
        Self: Sized,
    {
        builder.set_category(Some("Experimental"));

        #[rustfmt::skip]
        let pattern = generate_aob_pattern![
            0x66, 0x0F, 0x5A, 0xD8,                   // CVTPD2PS XMM3,XMM0           (magnitude -> float)
            0x48, 0x8B, 0x4F, 0x08,                   // MOV      RCX,[RDI + 8]       <- replaced
            0x48, 0x8B, 0x01,                         // MOV      RAX,[RCX]           <- replaced
            0x48, 0x8B, 0x17,                         // MOV      RDX,[RDI]
            0x48, 0x81, 0xC2, 0x80, 0x02, 0x00, 0x00, // ADD      RDX,0x280
            0x4C, 0x8D, 0x45, 0xC7,                   // LEA      R8,[RBP - 0x39]
            0xFF, 0x90, 0xA8, 0x01, 0x00, 0x00         // CALL     [RAX + 0x1a8]      (the engine's spawn-tsunami call)
        ];
        let site = builder
            .region
            .scan_aob_single(&pattern)
            .context("Error finding the spawnTsunami magnitude")?;
        let patch_at = site + 4; // the two MOVs right after CVTPD2PS
        let return_to = patch_at + ORIG.len();

        let bytes_at_patch = unsafe { std::slice::from_raw_parts(patch_at as *const u8, 7) };
        anyhow::ensure!(
            bytes_at_patch == ORIG,
            "spawnTsunami's magnitude handling isn't what was expected (game update?)"
        );

        let block = unsafe { alloc_near(patch_at)? };
        let factor_addr = block + FACTOR_OFS;
        let stub_addr = block + STUB_OFS;
        let scale_factor_addr = block + SCALE_FACTOR_OFS;
        let scale_stub_addr = block + STUB2_OFS;
        FACTOR_ADDR.store(factor_addr, Ordering::Relaxed);
        SCALE_FACTOR_ADDR.store(scale_factor_addr, Ordering::Relaxed);

        unsafe {
            // Start vanilla; the toggle's `on_value_changed` (and the slider's) apply
            // the configured values only once it is enabled.
            write_volatile(factor_addr as *mut f32, 1.0);
            write_volatile(scale_factor_addr as *mut f32, 1.0);
            let stub = build_stub(stub_addr, factor_addr, return_to);
            copy_nonoverlapping(stub.as_ptr(), stub_addr as *mut u8, stub.len());
        }

        let jmp_end = patch_at + 5;
        let rel = i32::try_from(stub_addr as isize - jmp_end as isize)
            .context("code cave is out of rel32 range of the patch site")?;
        let mut patch = vec![0xE9];
        patch.extend_from_slice(&rel.to_le_bytes());
        patch.extend_from_slice(&[0x90, 0x90]); // pad the 7-byte window

        let injection = Injection::new(patch_at, patch);
        anyhow::ensure!(
            injection.f_orig == ORIG,
            "spawnTsunami's magnitude handling isn't what was expected (game update?)"
        );

        builder
            .toggle("Tsunami Magnitude Multiplier", ENABLED_DEFAULTS)
            .tooltip(
                "Multiplies the magnitude of any tsunami started through the game's own\n\
                 spawnTsunami mechanism (the same one addon/mission scripts use). Affects\n\
                 physics, not just visuals. Unconfirmed how reliably the base game itself\n\
                 (outside scripts) routes tsunamis through this same path. Experimental.",
            )
            .config_key("tsunami_magnitude")
            .on_value_changed(|enabled| {
                ENABLED.store(enabled, Ordering::Relaxed);
                apply_settings();
            })
            .injection(injection, false)
            .build()?;

        builder
            .slider("Tsunami Magnitude Factor", FACTOR_DEFAULTS, FACTOR_MIN, FACTOR_MAX)
            .tooltip("How much to multiply tsunami magnitude and its ramp cap by (only used while the toggle above is on)")
            .config_key("tsunami_magnitude_factor")
            .on_value_changed(|factor| {
                MAG_FACTOR.store(factor, Ordering::Relaxed);
                apply_settings();
            })
            .disabled_when(|| !ENABLED.load(Ordering::Relaxed))
            .build()?;

        // --- ramp-rate control: redirect the ramp-rate constant itself (same technique as
        // the physics tick tweak's timestep constants), rather than a jump-to-stub, since
        // this is a plain rip-relative operand we can just point somewhere else.
        #[rustfmt::skip]
        let ramp_pattern = generate_aob_pattern![
            0xF3, 0x0F, 0x10, 0x81, 0xC4, 0x3B, 0x0B, 0x00, // MOVSS XMM0,[RCX + 0xb3bc4]   (current magnitude)
            0xF3, 0x0F, 0x10, 0x89, 0xC8, 0x3B, 0x0B, 0x00, // MOVSS XMM1,[RCX + 0xb3bc8]   (target/scale)
            0xF3, 0x0F, 0x58, 0x05, _, _, _, _,             // ADDSS XMM0,[rip -> ramp rate] <- redirected
            0x0F, 0x28, 0xD1,                               // MOVAPS XMM2,XMM1
            0xF3, 0x0F, 0x5D, 0xD0,                         // MINSS XMM2,XMM0
            0x0F, 0x2E, 0xD1,                               // UCOMISS XMM2,XMM1
            0xF3, 0x0F, 0x11, 0x91, 0xC4, 0x3B, 0x0B, 0x00  // MOVSS [RCX + 0xb3bc4],XMM2
        ];
        let ramp_site = builder
            .region
            .scan_aob_single(&ramp_pattern)
            .context("Error finding the tsunami ramp rate")?;
        let ramp_disp_at = ramp_site + 20; // the ADDSS's 4-byte rip-relative displacement

        // Read the game's own current ramp rate before we redirect it, so "factor 1.0" means
        // vanilla speed even if a future game update changes this constant.
        let original_ramp = unsafe {
            let disp = (ramp_disp_at as *const i32).read_unaligned();
            let const_addr = (ramp_disp_at as isize + 4 + disp as isize) as usize;
            (const_addr as *const f32).read_unaligned()
        };
        anyhow::ensure!(
            (0.0001..0.01).contains(&original_ramp),
            "tsunami ramp rate constant isn't what was expected ({original_ramp}); game update?"
        );

        let ramp_addr = block + RAMP_OFS;
        ORIGINAL_RAMP.store(original_ramp, Ordering::Relaxed);
        RAMP_ADDR.store(ramp_addr, Ordering::Relaxed);

        let new_disp = i32::try_from(ramp_addr as isize - (ramp_disp_at as isize + 4))
            .context("ramp-rate constant is out of rel32 range of its patch site")?;
        let mut ramp_injection = Injection::new(ramp_disp_at, new_disp.to_le_bytes().to_vec());
        anyhow::ensure!(
            ramp_injection.f_orig.len() == 4,
            "ramp-rate redirect is the wrong size (game update?)"
        );
        // Applied directly and kept alive for the tweak's lifetime, rather than through the
        // toggle/slider injection system: this redirect is meant to stay active
        // unconditionally once loaded (SliderBuilder's own `.injection()` takes a
        // `NumberInjection`, a different thing entirely, not a code patch like this one).
        ramp_injection.inject();

        // Multiply the ramp's target/scale by the same factor as the magnitude; otherwise
        // the ramp immediately clamps a boosted magnitude back down to vanilla scale.
        let scale_load_at = ramp_site + 8;
        let scale_stub = build_scale_stub(scale_stub_addr, scale_factor_addr, scale_load_at + 8);
        unsafe {
            copy_nonoverlapping(scale_stub.as_ptr(), scale_stub_addr as *mut u8, scale_stub.len());
        }
        let scale_jmp_end = scale_load_at + 5;
        let scale_rel = i32::try_from(scale_stub_addr as isize - scale_jmp_end as isize)
            .context("scale stub is out of rel32 range of the ramp site")?;
        let mut scale_patch = vec![0xE9];
        scale_patch.extend_from_slice(&scale_rel.to_le_bytes());
        scale_patch.extend_from_slice(&[0x90, 0x90, 0x90]); // fill the 8-byte MOVSS slot
        let mut scale_injection = Injection::new(scale_load_at, scale_patch);
        anyhow::ensure!(
            scale_injection.f_orig.len() == 8,
            "ramp scale load isn't what was expected (game update?)"
        );
        scale_injection.inject();

        apply_settings(); // vanilla values while the toggle is off

        builder
            .slider("Tsunami Ramp Speed Factor", RAMP_DEFAULTS, RAMP_MIN, RAMP_MAX)
            .tooltip(
                "How much faster than normal a tsunami ramps up to its full height.\n\
                 1.0 is vanilla speed (slow -- well over a minute to reach full height);\n\
                 higher values reach full height much sooner. Only used while the\n\
                 magnitude toggle above is on; mainly useful for actually seeing the\n\
                 effect of a magnitude change without a long wait.",
            )
            .config_key("tsunami_ramp_factor")
            .on_value_changed(|factor| {
                RAMP_FACTOR.store(factor, Ordering::Relaxed);
                apply_settings();
            })
            .disabled_when(|| !ENABLED.load(Ordering::Relaxed))
            .build()?;

        Ok(Self { _ramp_injection: ramp_injection, _scale_injection: scale_injection })
    }

    fn uninit(&mut self) -> anyhow::Result<()> {
        // The ramp redirect and scale stub point into our leaked code cave, so leave
        // them reading vanilla values even after the DLL is ejected.
        ENABLED.store(false, Ordering::Relaxed);
        apply_settings();
        Ok(())
    }
}