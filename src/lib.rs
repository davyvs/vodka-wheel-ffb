// SPDX-License-Identifier: GPL-3.0-or-later
//! stuur-ffb: steering wheel support with force feedback for VODKA.
//!
//! Loaded by VISE as a plain ASI from `plugins\`. Two parts:
//!
//! * Input. The wheel is not a gamepad for SDL. A manager thread opens it as a plain SDL joystick
//!   and adds a virtual SDL gamepad, "Stuur (FFB)", which VODKA picks up like any controller. SDL
//!   fills it from the wheel through `stuur\mapping.txt`, with a steering curve that lifts every
//!   wheel movement past the game's stick dead zone. The game's rumble for that pad arrives here
//!   instead of at the wheel, where SDL's DirectInput rumble would reset the force feedback.
//! * Force feedback. A script registered through ViceHook reads the player's vehicle with game
//!   natives every tick and drives DirectInput effects on the device object SDL holds for the wheel
//!   (the pointer after the GUID at the start of SDL's `joystick_hwdata`).
//!
//! Safety model: only passive effects are used (springs, a damper, friction) plus short zero-mean
//! vibration. There is no sustained constant force, so a wrong sign or a stalled game can at worst
//! leave the wheel sprung around a fixed point; it cannot spin the wheel to its lock. A watchdog
//! thread zeroes every effect when script ticks stop.

#![allow(non_snake_case)]

use std::ffi::{c_char, c_void, CStr};
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime};

type Handle = *mut c_void;

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> Handle;
    fn GetProcAddress(module: Handle, name: *const u8) -> *mut c_void;
    fn GetModuleFileNameW(module: Handle, buf: *mut u16, len: u32) -> u32;
    fn DisableThreadLibraryCalls(module: Handle) -> i32;
    fn GetCurrentProcess() -> Handle;
    fn VirtualQuery(address: *const c_void, info: *mut MemoryInfo, length: usize) -> usize;
    fn K32GetModuleInformation(process: Handle, module: Handle, info: *mut ModuleInfo, size: u32) -> i32;
}

/// `MEMORY_BASIC_INFORMATION` (x64).
#[repr(C)]
struct MemoryInfo {
    base: *mut c_void,
    allocation_base: *mut c_void,
    allocation_protect: u32,
    partition_id: u16,
    region_size: usize,
    state: u32,
    protect: u32,
    kind: u32,
}

#[repr(C)]
struct ModuleInfo {
    base: *mut c_void,
    size: u32,
    entry: *mut c_void,
}

/// Reads memory in this process only when every byte of it is committed and readable, so a wrong
/// guess about SDL's layout gives `None` instead of a crash. Only used on SDL's joystick while its
/// lock is held, so nothing frees the memory between the check and the read.
unsafe fn safe_read<T: Copy>(address: usize) -> Option<T> {
    const MEM_COMMIT: u32 = 0x1000;
    const READABLE: u32 = 0x02 | 0x04 | 0x08 | 0x20 | 0x40 | 0x80;
    const PAGE_GUARD: u32 = 0x100;
    let end = address.checked_add(std::mem::size_of::<T>())?;
    let mut at = address;
    while at < end {
        let mut info: MemoryInfo = std::mem::zeroed();
        if VirtualQuery(at as *const c_void, &mut info, std::mem::size_of::<MemoryInfo>()) == 0 {
            return None;
        }
        if info.state != MEM_COMMIT || info.protect & READABLE == 0 || info.protect & PAGE_GUARD != 0 {
            return None;
        }
        at = (info.base as usize).checked_add(info.region_size)?;
    }
    Some(std::ptr::read_unaligned(address as *const T))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Looks up an export and returns it as a function pointer of type `T`.
unsafe fn sym<T: Copy>(module: Handle, name: &str) -> Option<T> {
    debug_assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
    let mut bytes = name.as_bytes().to_vec();
    bytes.push(0);
    let p = GetProcAddress(module, bytes.as_ptr());
    if p.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy::<*mut c_void, T>(&p))
    }
}

// ------------------------------------------------------------------ paths and log

static MODULE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static START: OnceLock<Instant> = OnceLock::new();
static LOG: Mutex<Option<(File, u32)>> = Mutex::new(None);

fn now_ms() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// `<VODKA>\stuur`, found from this module's own path (`<VODKA>\plugins\stuur-ffb.asi`).
fn stuur_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("STUUR_FFB_DIR") {
        return Some(PathBuf::from(dir));
    }
    let mut buf = vec![0u16; 1024];
    let n = unsafe { GetModuleFileNameW(MODULE.load(Ordering::Relaxed), buf.as_mut_ptr(), buf.len() as u32) };
    if n == 0 {
        return None;
    }
    let path = PathBuf::from(String::from_utf16_lossy(&buf[..n as usize]));
    Some(path.parent()?.parent()?.join("stuur"))
}

fn log(msg: &str) {
    let Ok(mut guard) = LOG.lock() else { return };
    if guard.is_none() {
        let Some(dir) = stuur_dir() else { return };
        let Ok(file) = File::create(dir.join("ffb.log")) else { return };
        *guard = Some((file, 0));
    }
    if let Some((file, lines)) = guard.as_mut() {
        if *lines > 20_000 {
            return;
        }
        *lines += 1;
        let t = now_ms();
        let _ = writeln!(file, "[{:>6}.{:03}] {}", t / 1000, t % 1000, msg);
        let _ = file.flush();
    }
}

// ------------------------------------------------------------------ ViceHook

#[derive(Clone, Copy)]
struct Vice {
    script_register: unsafe extern "C" fn(Handle, extern "C" fn()),
    script_wait: unsafe extern "C" fn(u32),
    native_init: unsafe extern "C" fn(u64),
    native_push: unsafe extern "C" fn(u64),
    native_call: unsafe extern "C" fn() -> *mut u64,
}

static VICE: OnceLock<Vice> = OnceLock::new();

unsafe fn load_vice() -> Option<Vice> {
    let m = GetModuleHandleW(wide("ViceHook.dll").as_ptr());
    if m.is_null() {
        return None;
    }
    Some(Vice {
        script_register: sym(m, "scriptRegister")?,
        script_wait: sym(m, "scriptWait")?,
        native_init: sym(m, "nativeInit")?,
        native_push: sym(m, "nativePush64")?,
        native_call: sym(m, "nativeCall")?,
    })
}

/// Calls a native with 64-bit argument slots and returns its first four result slots.
unsafe fn native(v: &Vice, hash: u64, args: &[u64]) -> [u64; 4] {
    (v.native_init)(hash);
    for a in args {
        (v.native_push)(*a);
    }
    let r = (v.native_call)();
    if r.is_null() {
        [0; 4]
    } else {
        [*r, *r.add(1), *r.add(2), *r.add(3)]
    }
}

const PLAYER_PED_ID: u64 = 0x6471F11FF69D8A77; // ->h
const GET_VEHICLE_PED_IS_USING: u64 = 0xE5D157829F6B52FE; // h,b->h
const GET_ENTITY_SPEED: u64 = 0x5ACC207E04945AEF; // h->f32
const GET_ENTITY_SPEED_VECTOR: u64 = 0x95BE623A0D24F67E; // h,b->v3
const GET_ENTITY_FORWARD_VECTOR: u64 = 0xA44F6468DBED263F; // h->v3
const IS_ENTITY_IN_AIR: u64 = 0xB68DFF497791C813; // h->b
const GET_ENTITY_ROTATION_VELOCITY: u64 = 0x9749C5EA51F1FB46; // h->v3
const GET_VEHICLE_STEERING_ANGLE: u64 = 0x44C7D18B3358FD04; // h->f32 (private name, signature assumed)

fn f32_slot(slot: u64) -> f32 {
    f32::from_bits(slot as u32)
}

// ------------------------------------------------------------------ SDL3

#[repr(C)]
#[derive(Clone, Copy)]
struct SdlGuid {
    data: [u8; 16],
}

/// SDL 3.x `SDL_VirtualJoystickDesc` (136 bytes; checked by a test and accepted by the bundled SDL).
#[repr(C)]
struct VirtualDesc {
    version: u32,
    kind: u16,
    padding: u16,
    vendor_id: u16,
    product_id: u16,
    naxes: u16,
    nbuttons: u16,
    nballs: u16,
    nhats: u16,
    ntouchpads: u16,
    nsensors: u16,
    padding2: [u16; 2],
    button_mask: u32,
    axis_mask: u32,
    name: *const c_char,
    touchpads: *const c_void,
    sensors: *const c_void,
    userdata: *mut c_void,
    update: Option<unsafe extern "C" fn(*mut c_void)>,
    set_player_index: *const c_void,
    rumble: Option<unsafe extern "C" fn(*mut c_void, u16, u16) -> bool>,
    rumble_triggers: *const c_void,
    set_led: *const c_void,
    send_effect: *const c_void,
    set_sensors_enabled: *const c_void,
    cleanup: *const c_void,
}

const SDL_INIT_JOYSTICK: u32 = 0x200;
const SDL_JOYSTICK_TYPE_GAMEPAD: u16 = 1;

#[derive(Clone, Copy)]
struct Sdl {
    get_error: unsafe extern "C" fn() -> *const c_char,
    free: unsafe extern "C" fn(*mut c_void),
    was_init: unsafe extern "C" fn(u32) -> u32,
    lock_joysticks: unsafe extern "C" fn(),
    unlock_joysticks: unsafe extern "C" fn(),
    get_joysticks: unsafe extern "C" fn(*mut i32) -> *mut u32,
    get_joystick_guid_for_id: unsafe extern "C" fn(u32) -> SdlGuid,
    is_gamepad: unsafe extern "C" fn(u32) -> bool,
    open_joystick: unsafe extern "C" fn(u32) -> Handle,
    close_joystick: unsafe extern "C" fn(Handle),
    joystick_connected: unsafe extern "C" fn(Handle) -> bool,
    get_num_joystick_buttons: unsafe extern "C" fn(Handle) -> i32,
    get_joystick_axis: unsafe extern "C" fn(Handle, i32) -> i16,
    get_joystick_button: unsafe extern "C" fn(Handle, i32) -> bool,
    get_joystick_hat: unsafe extern "C" fn(Handle, i32) -> u8,
    attach_virtual_joystick: unsafe extern "C" fn(*const VirtualDesc) -> u32,
    detach_virtual_joystick: unsafe extern "C" fn(u32) -> bool,
    set_joystick_virtual_axis: unsafe extern "C" fn(Handle, i32, i16) -> bool,
    set_joystick_virtual_button: unsafe extern "C" fn(Handle, i32, bool) -> bool,
}

static SDL: OnceLock<Sdl> = OnceLock::new();

unsafe fn load_sdl() -> Option<Sdl> {
    let m = GetModuleHandleW(wide("SDL3.dll").as_ptr());
    if m.is_null() {
        return None;
    }
    Some(Sdl {
        get_error: sym(m, "SDL_GetError")?,
        free: sym(m, "SDL_free")?,
        was_init: sym(m, "SDL_WasInit")?,
        lock_joysticks: sym(m, "SDL_LockJoysticks")?,
        unlock_joysticks: sym(m, "SDL_UnlockJoysticks")?,
        get_joysticks: sym(m, "SDL_GetJoysticks")?,
        get_joystick_guid_for_id: sym(m, "SDL_GetJoystickGUIDForID")?,
        is_gamepad: sym(m, "SDL_IsGamepad")?,
        open_joystick: sym(m, "SDL_OpenJoystick")?,
        close_joystick: sym(m, "SDL_CloseJoystick")?,
        joystick_connected: sym(m, "SDL_JoystickConnected")?,
        get_num_joystick_buttons: sym(m, "SDL_GetNumJoystickButtons")?,
        get_joystick_axis: sym(m, "SDL_GetJoystickAxis")?,
        get_joystick_button: sym(m, "SDL_GetJoystickButton")?,
        get_joystick_hat: sym(m, "SDL_GetJoystickHat")?,
        attach_virtual_joystick: sym(m, "SDL_AttachVirtualJoystick")?,
        detach_virtual_joystick: sym(m, "SDL_DetachVirtualJoystick")?,
        set_joystick_virtual_axis: sym(m, "SDL_SetJoystickVirtualAxis")?,
        set_joystick_virtual_button: sym(m, "SDL_SetJoystickVirtualButton")?,
    })
}

unsafe fn sdl_error(sdl: &Sdl) -> String {
    let p = (sdl.get_error)();
    if p.is_null() {
        String::new()
    } else {
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

/// SDL's joystick lock, so DirectInput calls on the wheel never overlap SDL's own polling.
/// Lock order everywhere: `WHEEL` first, then this. Code that SDL calls with this lock held
/// (the virtual pad's callbacks) never takes `WHEEL`.
struct SdlLock<'a>(&'a Sdl);

impl<'a> SdlLock<'a> {
    unsafe fn new(sdl: &'a Sdl) -> Self {
        (sdl.lock_joysticks)();
        SdlLock(sdl)
    }
}

impl Drop for SdlLock<'_> {
    fn drop(&mut self) {
        unsafe { (self.0.unlock_joysticks)() }
    }
}

fn guid_hex(g: &SdlGuid) -> String {
    g.data.iter().map(|b| format!("{b:02x}")).collect()
}

/// The DirectInput device object behind an SDL joystick.
///
/// SDL's `joystick_hwdata` starts with the joystick's GUID followed by the `IDirectInputDevice8`
/// pointer. The joystick struct holds a pointer to it; it is found by its content, and every read
/// is checked, so an SDL build with another layout only makes this return `None`.
unsafe fn find_dinput_device(joystick: Handle, guid: &[u8; 16]) -> Option<*mut c_void> {
    let dinput = GetModuleHandleW(wide("dinput8.dll").as_ptr());
    if dinput.is_null() {
        return None;
    }
    let mut info = ModuleInfo { base: std::ptr::null_mut(), size: 0, entry: std::ptr::null_mut() };
    if K32GetModuleInformation(GetCurrentProcess(), dinput, &mut info, std::mem::size_of::<ModuleInfo>() as u32) == 0 {
        return None;
    }
    let image = info.base as usize..info.base as usize + info.size as usize;
    for offset in (0..2048usize).step_by(8) {
        let Some(p) = safe_read::<usize>(joystick as usize + offset) else { break };
        if p < 0x10000 || p % 8 != 0 {
            continue;
        }
        let Some(head) = safe_read::<[u8; 24]>(p) else { continue };
        if head[..16] != guid[..] {
            continue;
        }
        let device = usize::from_le_bytes(head[16..24].try_into().unwrap());
        if device < 0x10000 {
            continue;
        }
        // A real device object has its vtable inside dinput8.dll.
        if let Some(vtable) = safe_read::<usize>(device) {
            if image.contains(&vtable) {
                return Some(device as *mut c_void);
            }
        }
    }
    None
}

// ------------------------------------------------------------------ DirectInput force feedback

#[repr(C)]
struct Guid {
    d1: u32,
    d2: u16,
    d3: u16,
    d4: [u8; 8],
}

const fn effect_guid(last: u32) -> Guid {
    Guid { d1: 0x1354_1C00 | last, d2: 0x8E33, d3: 0x11D0, d4: [0x9A, 0xD0, 0x00, 0xA0, 0xC9, 0xA0, 0x6E, 0x35] }
}

static GUID_SINE: Guid = effect_guid(0x23);
static GUID_SPRING: Guid = effect_guid(0x27);
static GUID_DAMPER: Guid = effect_guid(0x28);
static GUID_FRICTION: Guid = effect_guid(0x2A);

#[repr(C)]
struct DiEffect {
    size: u32,
    flags: u32,
    duration: u32,
    sample_period: u32,
    gain: u32,
    trigger_button: u32,
    trigger_repeat: u32,
    axes_count: u32,
    axes: *mut u32,
    direction: *mut i32,
    envelope: *mut c_void,
    params_size: u32,
    params: *mut c_void,
    start_delay: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DiCondition {
    offset: i32,
    positive_coefficient: i32,
    negative_coefficient: i32,
    positive_saturation: u32,
    negative_saturation: u32,
    dead_band: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DiPeriodic {
    magnitude: u32,
    offset: i32,
    phase: u32,
    period: u32,
}

const DIEFF_OBJECTOFFSETS: u32 = 0x2;
const DIEFF_CARTESIAN: u32 = 0x10;
const DIEP_TYPESPECIFICPARAMS: u32 = 0x100;
const DI_INFINITE: u32 = 0xFFFF_FFFF;
const DIEB_NOTRIGGER: u32 = 0xFFFF_FFFF;
const DI_NOMINAL_MAX: i32 = 10_000;
const DIEGES_PLAYING: u32 = 0x1;
const DISFFC_SETACTUATORSON: u32 = 0x10;
const DIERR_INPUTLOST: i32 = 0x8007_001Eu32 as i32;
const DIERR_NOTACQUIRED: i32 = 0x8007_000Cu32 as i32;
const DIERR_NOTEXCLUSIVEACQUIRED: i32 = 0x8004_0205u32 as i32;

// Vtable slots of IDirectInputDevice8 and IDirectInputEffect.
const DEV_ACQUIRE: usize = 7;
const DEV_CREATE_EFFECT: usize = 18;
const DEV_SEND_FF_COMMAND: usize = 22;
const FX_RELEASE: usize = 2;
const FX_SET_PARAMETERS: usize = 6;
const FX_START: usize = 7;
const FX_GET_STATUS: usize = 9;

/// The function in slot `index` of a COM object's vtable.
unsafe fn method<T: Copy>(object: *mut c_void, index: usize) -> T {
    let vtable = *(object as *const *const *const c_void);
    std::mem::transmute_copy::<*const c_void, T>(&*vtable.add(index))
}

type AcquireFn = unsafe extern "system" fn(*mut c_void) -> i32;
type CreateEffectFn = unsafe extern "system" fn(*mut c_void, *const Guid, *const DiEffect, *mut *mut c_void, *mut c_void) -> i32;
type SendCommandFn = unsafe extern "system" fn(*mut c_void, u32) -> i32;
type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;
type SetParametersFn = unsafe extern "system" fn(*mut c_void, *const DiEffect, u32) -> i32;
type StartFn = unsafe extern "system" fn(*mut c_void, u32, u32) -> i32;
type GetStatusFn = unsafe extern "system" fn(*mut c_void, *mut u32) -> i32;

/// A DIEFFECT that lasts until stopped, on one axis, around the given type-specific block.
fn di_effect<P>(axis: &mut u32, direction: &mut i32, params: &mut P) -> DiEffect {
    DiEffect {
        size: std::mem::size_of::<DiEffect>() as u32,
        flags: DIEFF_CARTESIAN | DIEFF_OBJECTOFFSETS,
        duration: DI_INFINITE,
        sample_period: 0,
        gain: DI_NOMINAL_MAX as u32,
        trigger_button: DIEB_NOTRIGGER,
        trigger_repeat: 0,
        axes_count: 1,
        axes: axis,
        direction,
        envelope: std::ptr::null_mut(),
        params_size: std::mem::size_of::<P>() as u32,
        params: params as *mut P as *mut c_void,
        start_delay: 0,
    }
}

/// Spring, damper or friction. Units are DirectInput's: 0..10000, the centre -10000..10000.
fn di_condition(coefficient: i32, saturation: i32, centre: i32) -> DiCondition {
    let c = coefficient.clamp(0, DI_NOMINAL_MAX);
    let s = saturation.clamp(0, DI_NOMINAL_MAX) as u32;
    DiCondition {
        offset: centre.clamp(-DI_NOMINAL_MAX, DI_NOMINAL_MAX),
        positive_coefficient: c,
        negative_coefficient: c,
        positive_saturation: s,
        negative_saturation: s,
        dead_band: 0,
    }
}

/// Zero-mean vibration with a 28 ms period (about 36 Hz).
fn di_sine(magnitude: i32) -> DiPeriodic {
    DiPeriodic { magnitude: magnitude.clamp(0, DI_NOMINAL_MAX) as u32, offset: 0, phase: 0, period: 28_000 }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DiEnvelope {
    size: u32,
    attack_level: u32,
    attack_time: u32,
    fade_level: u32,
    fade_time: u32,
}

const DIEP_DURATION: u32 = 0x1;
const DIEP_ENVELOPE: u32 = 0x80;
const DIEP_START: u32 = 0x2000_0000;

/// A knock: a short burst (two swings of 22 Hz) that fades out, played by the wheel itself.
const KNOCK_US: u32 = 130_000;

fn di_knock(magnitude: i32) -> (DiPeriodic, DiEnvelope) {
    let m = magnitude.clamp(0, DI_NOMINAL_MAX) as u32;
    let periodic = DiPeriodic { magnitude: m, offset: 0, phase: 0, period: 45_000 };
    let envelope = DiEnvelope {
        size: std::mem::size_of::<DiEnvelope>() as u32,
        attack_level: m,
        attack_time: 0,
        fade_level: 0,
        fade_time: 100_000,
    };
    (periodic, envelope)
}

// ------------------------------------------------------------------ input: mapping.txt and the virtual pad

/// Gamepad targets in SDL's order: buttons 0..=14, then axes LEFTX, LEFTY, RIGHTX, RIGHTY, LT, RT.
const TARGETS: [&str; 21] = [
    "a", "b", "x", "y", "back", "guide", "start", "leftstick", "rightstick", "leftshoulder", "rightshoulder",
    "dpup", "dpdown", "dpleft", "dpright", "leftx", "lefty", "rightx", "righty", "lefttrigger", "righttrigger",
];
const T_LEFTX: usize = 15;
const T_LT: usize = 19;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Source {
    Button(i32),
    Hat(i32, u8),
    /// `half`: 0 the whole axis, 1 its positive half (`+aN`), -1 its negative half (`-aN`).
    Axis { index: i32, half: i8, invert: bool },
}

/// Devices the mapping reads from: a wheel, and for example pedals on their own USB connection.
const MAX_DEVICES: usize = 4;

/// One device of the mapping. Several GUIDs are the same device in another mode (a Fanatec base
/// in PC or compatibility mode); only one of them is connected at a time.
struct DeviceSpec {
    guids: Vec<String>,
    name: String,
}

struct InputMap {
    devices: Vec<DeviceSpec>,
    /// Per gamepad target: which device, and what on it.
    targets: [Option<(usize, Source)>; 21],
}

impl InputMap {
    /// The device with the steering axis: the one that gets the force feedback.
    fn wheel(&self) -> usize {
        self.targets[T_LEFTX].map_or(0, |t| t.0)
    }
}

fn parse_source(s: &str) -> Option<Source> {
    let s = s.trim();
    let (invert, s) = match s.strip_suffix('~') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let (half, s) = if let Some(r) = s.strip_prefix('+') {
        (1, r)
    } else if let Some(r) = s.strip_prefix('-') {
        (-1, r)
    } else {
        (0, s)
    };
    if let Some(n) = s.strip_prefix('a') {
        return Some(Source::Axis { index: n.parse().ok()?, half, invert });
    }
    if half != 0 || invert {
        return None;
    }
    if let Some(n) = s.strip_prefix('b') {
        return Some(Source::Button(n.parse().ok()?));
    }
    if let Some(r) = s.strip_prefix('h') {
        let (h, m) = r.split_once('.')?;
        return Some(Source::Hat(h.parse().ok()?, m.parse().ok()?));
    }
    None
}

/// Reads the SDL mapping lines the wizard writes: `GUID,name,target:source,...`, one line per
/// device. Lines with the same bindings are one device under several GUIDs (a base's PC and
/// compatibility modes). The first binding for a target wins.
fn parse_mapping(text: &str) -> Option<InputMap> {
    let mut devices: Vec<(DeviceSpec, String)> = Vec::new();
    let mut targets = [None; 21];
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let mut parts = line.splitn(3, ',');
        let (Some(guid), Some(name)) = (parts.next(), parts.next()) else { continue };
        let guid = guid.trim().to_ascii_lowercase();
        let body = parts.next().unwrap_or("").trim().trim_end_matches(',').to_string();
        if let Some((spec, _)) = devices.iter_mut().find(|(_, b)| *b == body) {
            spec.guids.push(guid);
            continue;
        }
        if devices.len() == MAX_DEVICES {
            continue;
        }
        let index = devices.len();
        for p in body.split(',') {
            let Some((k, v)) = p.split_once(':') else { continue };
            if let (Some(i), Some(src)) = (TARGETS.iter().position(|t| *t == k.trim()), parse_source(v)) {
                if targets[i].is_none() {
                    targets[i] = Some((index, src));
                }
            }
        }
        devices.push((DeviceSpec { guids: vec![guid], name: name.trim().to_string() }, body));
    }
    if devices.is_empty() || targets[T_LEFTX].is_none() {
        None
    } else {
        Some(InputMap { devices: devices.into_iter().map(|(d, _)| d).collect(), targets })
    }
}

static INPUT: RwLock<Option<Arc<InputMap>>> = RwLock::new(None);

/// The mapping, cloned out so no lock is held across SDL calls.
fn current_map() -> Option<Arc<InputMap>> {
    INPUT.read().ok()?.clone()
}

/// The mapping's devices (wheel, pedals...), opened as plain SDL joysticks by the manager thread,
/// in the order of `InputMap::devices`.
static DEV_JOY: [AtomicPtr<c_void>; MAX_DEVICES] = [const { AtomicPtr::new(std::ptr::null_mut()) }; MAX_DEVICES];
/// Our virtual gamepad, as an opened SDL joystick.
static VPAD_JOY: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
/// Per device, the axes that have reported something other than 0. Until then a pedal's 0 means
/// "not read yet", not "half pressed".
static AXIS_SEEN: [AtomicU64; MAX_DEVICES] = [const { AtomicU64::new(0) }; MAX_DEVICES];

/// The opened joystick of a mapping device, or null.
fn device_joy(index: usize) -> Handle {
    DEV_JOY.get(index).map_or(std::ptr::null_mut(), |p| p.load(Ordering::Acquire))
}
/// The game's rumble on the virtual pad, 0..65535.
static RUMBLE: AtomicU32 = AtomicU32::new(0);
/// Steering curve, as f32 bits: anti dead zone, gain, pedal anti dead zone.
static STEER_ADZ: AtomicU32 = AtomicU32::new(0x3E61_47AE); // 0.22
static STEER_GAIN: AtomicU32 = AtomicU32::new(0x3F80_0000); // 1.0
static PEDAL_ADZ: AtomicU32 = AtomicU32::new(0);
/// The last steering value sent to the game (f32 bits), for the log.
static STEER_OUT: AtomicU32 = AtomicU32::new(0);

fn load_f32(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}

fn axis_value(raw: i16, half: i8, invert: bool) -> f32 {
    let mut v = (raw as f32 / 32767.0).clamp(-1.0, 1.0);
    if invert {
        v = -v;
    }
    match half {
        1 => v.max(0.0),
        -1 => (-v).max(0.0),
        _ => v,
    }
}

/// A source's value: -1..1 for a whole axis, 0..1 for a half axis, a button or a hat.
/// `None` for a whole axis that has not reported anything yet.
unsafe fn read_source(sdl: &Sdl, device: usize, joy: Handle, src: Source) -> Option<f32> {
    match src {
        Source::Button(b) => Some(if (sdl.get_joystick_button)(joy, b) { 1.0 } else { 0.0 }),
        Source::Hat(h, m) => Some(if (sdl.get_joystick_hat)(joy, h) & m != 0 { 1.0 } else { 0.0 }),
        Source::Axis { index, half, invert } => {
            let raw = (sdl.get_joystick_axis)(joy, index);
            let bit = 1u64 << (index.clamp(0, 63) as u32);
            let seen = &AXIS_SEEN[device.min(MAX_DEVICES - 1)];
            if raw != 0 {
                seen.fetch_or(bit, Ordering::Relaxed);
            } else if seen.load(Ordering::Relaxed) & bit == 0 {
                return None;
            }
            Some(axis_value(raw, half, invert))
        }
    }
}

/// Steering for the game: the wheel position times `gain`, then lifted past the game's stick dead
/// zone so the smallest turn of the wheel already steers.
fn steer_curve(x: f32, gain: f32, adz: f32) -> f32 {
    let x = (x * gain).clamp(-1.0, 1.0);
    let a = x.abs();
    if a < 0.002 {
        return 0.0;
    }
    (adz + (1.0 - adz) * a).min(1.0).copysign(x)
}

fn pedal_curve(t: f32, adz: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.01 {
        0.0
    } else {
        (adz + (1.0 - adz) * t).min(1.0)
    }
}

fn to_stick(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

/// SDL's virtual trigger axes run from -32768 (released) to 32767 (fully pressed).
fn to_trigger(t: f32) -> i16 {
    (-32768.0 + t.clamp(0.0, 1.0) * 65535.0).round() as i16
}

/// Fills the virtual pad from the wheel. SDL calls this from VODKA's input thread, inside
/// `SDL_UpdateJoysticks`, with its joystick lock held.
unsafe fn fill_vpad() {
    let Some(sdl) = SDL.get() else { return };
    let vpad = VPAD_JOY.load(Ordering::Acquire);
    if vpad.is_null() {
        return;
    }
    let mut axes = [0i16; 6];
    axes[4] = to_trigger(0.0);
    axes[5] = to_trigger(0.0);
    let mut buttons = [false; 15];
    if let Some(map) = current_map() {
        let (adz, gain, pedal_adz) = (load_f32(&STEER_ADZ), load_f32(&STEER_GAIN), load_f32(&PEDAL_ADZ));
        for (i, target) in map.targets.iter().enumerate() {
            let Some((device, src)) = *target else { continue };
            let joy = device_joy(device);
            if joy.is_null() {
                continue;
            }
            let whole_axis = matches!(src, Source::Axis { half: 0, .. });
            let Some(v) = read_source(sdl, device, joy, src) else { continue };
            match i {
                0..=14 => buttons[i] = if whole_axis { v > 0.0 } else { v > 0.5 },
                T_LEFTX => {
                    let u = steer_curve(v, gain, adz);
                    STEER_OUT.store(u.to_bits(), Ordering::Relaxed);
                    axes[0] = to_stick(u);
                }
                16..=18 => axes[i - T_LEFTX] = to_stick(v),
                _ => {
                    let t = if whole_axis { (v + 1.0) * 0.5 } else { v };
                    axes[i - T_LEFTX] = to_trigger(pedal_curve(t, pedal_adz));
                }
            }
        }
    }
    for (i, a) in axes.iter().enumerate() {
        (sdl.set_joystick_virtual_axis)(vpad, i as i32, *a);
    }
    for (i, b) in buttons.iter().enumerate() {
        (sdl.set_joystick_virtual_button)(vpad, i as i32, *b);
    }
}

unsafe extern "C" fn vpad_update(_userdata: *mut c_void) {
    let _ = std::panic::catch_unwind(|| unsafe { fill_vpad() });
}

/// The game's rumble for the virtual pad. Only noted here; the force feedback tick plays it.
unsafe extern "C" fn vpad_rumble(_userdata: *mut c_void, low: u16, high: u16) -> bool {
    RUMBLE.store(low.max(high) as u32, Ordering::Relaxed);
    true
}

unsafe fn attach_vpad(sdl: &Sdl) -> Result<u32, String> {
    let desc = VirtualDesc {
        version: std::mem::size_of::<VirtualDesc>() as u32,
        kind: SDL_JOYSTICK_TYPE_GAMEPAD,
        padding: 0,
        vendor_id: 0,
        product_id: 0,
        naxes: 6,
        nbuttons: 15,
        nballs: 0,
        nhats: 0,
        ntouchpads: 0,
        nsensors: 0,
        padding2: [0; 2],
        button_mask: 0x7FFF,
        axis_mask: 0x3F,
        name: c"Stuur (FFB)".as_ptr(),
        touchpads: std::ptr::null(),
        sensors: std::ptr::null(),
        userdata: std::ptr::null_mut(),
        update: Some(vpad_update),
        set_player_index: std::ptr::null(),
        rumble: Some(vpad_rumble),
        rumble_triggers: std::ptr::null(),
        set_led: std::ptr::null(),
        send_effect: std::ptr::null(),
        set_sensors_enabled: std::ptr::null(),
        cleanup: std::ptr::null(),
    };
    let id = (sdl.attach_virtual_joystick)(&desc);
    if id == 0 {
        return Err(format!("SDL_AttachVirtualJoystick: {}", sdl_error(sdl)));
    }
    let j = (sdl.open_joystick)(id);
    if j.is_null() {
        let e = sdl_error(sdl);
        (sdl.detach_virtual_joystick)(id);
        return Err(format!("opening the virtual pad: {e}"));
    }
    VPAD_JOY.store(j, Ordering::Release);
    Ok(id)
}

/// Finds a mapping device among SDL's joysticks. A Fanatec base shows up twice with one GUID; the
/// real one is the one with the most buttons. Returns the opened joystick, its id, GUID and button
/// count.
unsafe fn find_device(sdl: &Sdl, spec: &DeviceSpec) -> Result<(Handle, u32, SdlGuid, i32), String> {
    let mut count = 0i32;
    let ids = (sdl.get_joysticks)(&mut count);
    if ids.is_null() {
        return Err(format!("SDL_GetJoysticks: {}", sdl_error(sdl)));
    }
    let list: Vec<u32> = (0..count.max(0) as usize).map(|i| *ids.add(i)).collect();
    (sdl.free)(ids as *mut c_void);
    let mut best: Option<(Handle, u32, SdlGuid, i32)> = None;
    for id in list {
        let guid = (sdl.get_joystick_guid_for_id)(id);
        if !spec.guids.contains(&guid_hex(&guid)) {
            continue;
        }
        let j = (sdl.open_joystick)(id);
        if j.is_null() {
            continue;
        }
        let buttons = (sdl.get_num_joystick_buttons)(j);
        if best.map_or(true, |b| buttons > b.3) {
            if let Some(old) = best.replace((j, id, guid, buttons)) {
                (sdl.close_joystick)(old.0);
            }
        } else {
            (sdl.close_joystick)(j);
        }
    }
    best.ok_or_else(|| format!("\"{}\" from stuur\\mapping.txt is not connected (is it on, in PC mode?)", spec.name))
}

// ------------------------------------------------------------------ force feedback effects on the wheel

/// Springs stacked for more stiffness than one condition effect allows (100 % force per unit of
/// travel each). Fewer means less USB traffic at 100 updates a second.
const SPRINGS: usize = 3;

/// What the effects are set to, in DirectInput units. Unchanged values are not sent again.
#[derive(Clone, Copy, PartialEq, Default, Debug)]
struct Output {
    spring_coeff: i32, // per spring
    spring_sat: i32,   // per spring
    centre: i32,
    damper: i32,
    friction: i32,
    sine: i32,
}

struct Wheel {
    device: *mut c_void,
    axis_offset: u32,
    springs: [*mut c_void; SPRINGS],
    damper: *mut c_void,
    friction: *mut c_void,
    sine: *mut c_void,
    knock: *mut c_void,
    sent: Option<Output>,
    restarts: u32,
    status_works: bool,
    last_kick_ms: u64,
}

// The pointers are only used while the mutex is held.
unsafe impl Send for Wheel {}

static WHEEL: Mutex<Option<Wheel>> = Mutex::new(None);
/// When the effects were made (0: no force feedback yet), for the soft start.
static FFB_OPENED_MS: AtomicU64 = AtomicU64::new(0);
static LAST_TICK_MS: AtomicU64 = AtomicU64::new(0);
static STALLED: AtomicBool = AtomicBool::new(false);

impl Wheel {
    /// Sets an effect's type-specific parameters, re-acquiring the device once if SDL lost it.
    unsafe fn set<P>(&self, effect: *mut c_void, params: &mut P) -> i32 {
        let (mut axis, mut direction) = (self.axis_offset, 1i32);
        let e = di_effect(&mut axis, &mut direction, params);
        let set: SetParametersFn = method(effect, FX_SET_PARAMETERS);
        let mut hr = set(effect, &e, DIEP_TYPESPECIFICPARAMS);
        if hr == DIERR_INPUTLOST || hr == DIERR_NOTACQUIRED || hr == DIERR_NOTEXCLUSIVEACQUIRED {
            let acquire: AcquireFn = method(self.device, DEV_ACQUIRE);
            acquire(self.device);
            hr = set(effect, &e, DIEP_TYPESPECIFICPARAMS);
        }
        hr
    }

    unsafe fn apply(&mut self, out: Output) {
        if self.sent == Some(out) {
            return;
        }
        let changed = |f: fn(&Output) -> i32| self.sent.map_or(true, |s| f(&s) != f(&out));
        if changed(|o| o.spring_coeff) || changed(|o| o.spring_sat) || changed(|o| o.centre) {
            let mut c = di_condition(out.spring_coeff, out.spring_sat, out.centre);
            for fx in self.springs {
                self.set(fx, &mut c);
            }
        }
        if changed(|o| o.damper) {
            self.set(self.damper, &mut di_condition(out.damper, DI_NOMINAL_MAX, 0));
        }
        if changed(|o| o.friction) {
            self.set(self.friction, &mut di_condition(out.friction, DI_NOMINAL_MAX, 0));
        }
        if changed(|o| o.sine) {
            self.set(self.sine, &mut di_sine(out.sine));
        }
        self.sent = Some(out);
    }

    /// Starts every effect; returns the first failure, or 0.
    unsafe fn start_all(&mut self) -> i32 {
        let mut first_error = 0;
        for fx in self.springs.into_iter().chain([self.damper, self.friction, self.sine]) {
            let start: StartFn = method(fx, FX_START);
            let hr = start(fx, 1, 0);
            if hr < 0 && first_error == 0 {
                first_error = hr;
            }
        }
        first_error
    }

    /// Something reset the device (it stops and unloads every effect): send the parameters again
    /// and restart.
    unsafe fn ensure_running(&mut self) {
        let mut flags = 0u32;
        let status: GetStatusFn = method(self.springs[0], FX_GET_STATUS);
        let hr = status(self.springs[0], &mut flags);
        let now = now_ms();
        if hr >= 0 {
            self.status_works = true;
            if flags & DIEGES_PLAYING != 0 {
                return;
            }
        } else if now < self.last_kick_ms + 2000 {
            return;
        }
        self.last_kick_ms = now;
        // Another program that opens the wheel takes DirectInput's exclusive access away, and the
        // effects are unloaded with it. Take the access back first, then load and start them again.
        let acquire: AcquireFn = method(self.device, DEV_ACQUIRE);
        let acquired = acquire(self.device);
        if let Some(out) = self.sent.take() {
            self.apply(out);
        }
        let started = self.start_all();
        self.restarts += 1;
        if self.restarts <= 5 || self.restarts % 50 == 0 {
            log(&format!(
                "effects were not playing (status 0x{:08x}); acquire 0x{:08x}, start 0x{:08x}; restarted ({} so far)",
                hr as u32, acquired as u32, started as u32, self.restarts
            ));
        }
    }

    /// Plays a knock of the given strength (DirectInput units).
    unsafe fn knock(&self, magnitude: i32) -> i32 {
        if self.knock.is_null() {
            return -1;
        }
        let (mut periodic, mut envelope) = di_knock(magnitude);
        let (mut axis, mut direction) = (self.axis_offset, 1i32);
        let mut e = di_effect(&mut axis, &mut direction, &mut periodic);
        e.duration = KNOCK_US;
        e.envelope = &mut envelope as *mut DiEnvelope as *mut c_void;
        let flags = DIEP_TYPESPECIFICPARAMS | DIEP_ENVELOPE | DIEP_DURATION | DIEP_START;
        let set: SetParametersFn = method(self.knock, FX_SET_PARAMETERS);
        let mut hr = set(self.knock, &e, flags);
        if hr == DIERR_INPUTLOST {
            let acquire: AcquireFn = method(self.device, DEV_ACQUIRE);
            acquire(self.device);
            hr = set(self.knock, &e, flags);
        }
        hr
    }

    unsafe fn release(&mut self) {
        for fx in self.springs.into_iter().chain([self.damper, self.friction, self.sine, self.knock]) {
            if !fx.is_null() {
                let release: ReleaseFn = method(fx, FX_RELEASE);
                release(fx);
            }
        }
    }
}

unsafe fn create_effect<P>(device: *mut c_void, guid: &Guid, axis_offset: u32, params: &mut P) -> Result<*mut c_void, i32> {
    let (mut axis, mut direction) = (axis_offset, 1i32);
    let e = di_effect(&mut axis, &mut direction, params);
    let mut fx: *mut c_void = std::ptr::null_mut();
    let create: CreateEffectFn = method(device, DEV_CREATE_EFFECT);
    let hr = create(device, guid, &e, &mut fx, std::ptr::null_mut());
    if hr < 0 || fx.is_null() {
        Err(hr)
    } else {
        Ok(fx)
    }
}

/// Creates the effects on the DirectInput device SDL holds for the wheel. Call with SDL's lock held.
unsafe fn create_ffb(joystick: Handle, guid: &SdlGuid) -> Result<Wheel, String> {
    let device = find_dinput_device(joystick, &guid.data)
        .ok_or("the DirectInput device behind SDL's joystick was not found (another SDL build?)")?;
    let command: SendCommandFn = method(device, DEV_SEND_FF_COMMAND);
    command(device, DISFFC_SETACTUATORSON);

    // The force feedback axis is normally X; try the other axes of the joystick data format too.
    let mut first: Option<(*mut c_void, u32)> = None;
    let mut last_error = 0i32;
    for axis_offset in [0u32, 4, 8, 12, 16, 20] {
        match create_effect(device, &GUID_SPRING, axis_offset, &mut di_condition(0, 0, 0)) {
            Ok(fx) => {
                first = Some((fx, axis_offset));
                break;
            }
            Err(hr) => last_error = hr,
        }
    }
    let (first_spring, axis_offset) =
        first.ok_or_else(|| format!("the wheel refused a spring effect (DirectInput error 0x{:08x})", last_error as u32))?;

    let mut wheel = Wheel {
        device,
        axis_offset,
        springs: [std::ptr::null_mut(); SPRINGS],
        damper: std::ptr::null_mut(),
        friction: std::ptr::null_mut(),
        sine: std::ptr::null_mut(),
        knock: std::ptr::null_mut(),
        sent: None,
        restarts: 0,
        status_works: false,
        last_kick_ms: 0,
    };
    wheel.springs[0] = first_spring;
    let mut error = None;
    for i in 1..SPRINGS {
        match create_effect(device, &GUID_SPRING, axis_offset, &mut di_condition(0, 0, 0)) {
            Ok(fx) => wheel.springs[i] = fx,
            Err(hr) => error = Some(("spring", hr)),
        }
    }
    match create_effect(device, &GUID_DAMPER, axis_offset, &mut di_condition(0, DI_NOMINAL_MAX, 0)) {
        Ok(fx) => wheel.damper = fx,
        Err(hr) => error = Some(("damper", hr)),
    }
    match create_effect(device, &GUID_FRICTION, axis_offset, &mut di_condition(0, DI_NOMINAL_MAX, 0)) {
        Ok(fx) => wheel.friction = fx,
        Err(hr) => error = Some(("friction", hr)),
    }
    match create_effect(device, &GUID_SINE, axis_offset, &mut di_sine(0)) {
        Ok(fx) => wheel.sine = fx,
        Err(hr) => error = Some(("vibration", hr)),
    }
    if let Some((what, hr)) = error {
        wheel.release();
        return Err(format!("the wheel refused a {what} effect (DirectInput error 0x{:08x})", hr as u32));
    }
    // The knock effect is optional: without it bumps and crashes are simply not felt.
    {
        let (mut periodic, mut envelope) = di_knock(0);
        let (mut axis, mut direction) = (axis_offset, 1i32);
        let mut e = di_effect(&mut axis, &mut direction, &mut periodic);
        e.duration = KNOCK_US;
        e.envelope = &mut envelope as *mut DiEnvelope as *mut c_void;
        let mut fx: *mut c_void = std::ptr::null_mut();
        let create: CreateEffectFn = method(device, DEV_CREATE_EFFECT);
        let hr = create(device, &GUID_SINE, &e, &mut fx, std::ptr::null_mut());
        if hr >= 0 && !fx.is_null() {
            wheel.knock = fx;
        } else {
            log(&format!("no knock effect (DirectInput error 0x{:08x}): bumps and crashes are not felt", hr as u32));
        }
    }
    wheel.start_all();
    log(&format!("force feedback ready on data offset {axis_offset}"));
    Ok(wheel)
}

/// What the force model wants, per game tick. The output thread eases towards it at 100 Hz.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Targets {
    /// Where the front wheels are heading, as a wheel position (-1..1).
    centre: f32,
    /// Cornering load, as a force (+ = towards the right).
    corner: f32,
    /// Spring stiffness: force per unit of wheel travel.
    stiffness: f32,
    /// Spring force limit.
    fmax: f32,
    damper: f32,
    friction: f32,
    /// Vibration strength.
    sine: f32,
    /// 0..1, how much the car slides sideways.
    slide: f32,
    /// Road detail: a small, quick shift of the spring centre (wheel units).
    kick: f32,
}

impl Targets {
    const ZERO: Targets = Targets {
        centre: 0.0,
        corner: 0.0,
        stiffness: 0.0,
        fmax: 0.0,
        damper: 0.0,
        friction: 0.0,
        sine: 0.0,
        slide: 0.0,
        kick: 0.0,
    };
}

/// Turns targets into effect parameters, smoothly, 100 times a second.
#[derive(Default, Debug)]
struct Shaper {
    centre: f32,
    corner: f32,
    stiffness: f32,
    fmax: f32,
    damper: f32,
    friction: f32,
    sine: f32,
    kick: f32,
}

impl Shaper {
    /// One step of `dt` seconds towards `t`, for the wheel at `x` right now.
    fn step(&mut self, t: &Targets, x: f32, dt: f32) -> Output {
        self.centre = ease(self.centre, t.centre, dt, 0.05);
        self.corner = ease(self.corner, t.corner, dt, 0.05);
        self.stiffness = ease(self.stiffness, t.stiffness, dt, 0.06);
        self.fmax = ease(self.fmax, t.fmax, dt, 0.06);
        self.damper = ease(self.damper, t.damper, dt, 0.10);
        self.friction = ease(self.friction, t.friction, dt, 0.10);
        self.sine = ease(self.sine, t.sine, dt, 0.015);
        self.kick = ease(self.kick, t.kick, dt, 0.02);

        let stiffness = self.stiffness.clamp(0.05, SPRINGS as f32);
        // The cornering load pulls only towards where the front wheels are heading, and lets go as
        // the wheel gets there; and only a wheel turned into the corner, back towards straight.
        // Pushing further would swing the wheel from side to side, because the car lags behind it.
        let to_centre = self.centre - x;
        let corner = if to_centre * self.corner > 0.0 && x * self.corner < 0.0 {
            self.corner * clamp01(to_centre.abs() / 0.06) * clamp01(x.abs() / 0.06)
        } else {
            0.0
        };
        let shift = (corner / stiffness).clamp(-0.5, 0.5);
        let target = (self.centre + shift).clamp(-0.6, 0.6);
        let mut limit = (self.fmax + corner.abs()).min(1.0);
        if t.slide < 0.3 {
            // Without a slide nothing may pull the wheel further out than it is: such a pull fades
            // out (instead of being cut, which feels like a notch).
            let outward = if x >= 0.0 { target - x } else { x - target };
            limit *= 1.0 - 0.98 * smoothstep(outward, 0.0, 0.04);
        }
        let per = SPRINGS as f32;
        let q = |v: f32| (clamp01(v) * DI_NOMINAL_MAX as f32) as i32;
        Output {
            spring_coeff: q(stiffness / per),
            spring_sat: q(limit / per),
            centre: ((target + self.kick).clamp(-1.0, 1.0) * DI_NOMINAL_MAX as f32) as i32,
            damper: q(self.damper),
            friction: q(self.friction),
            sine: q(self.sine),
        }
    }
}

/// Whether `new` differs enough from what the wheel has to be worth a USB message.
fn significant(new: &Output, old: &Output) -> bool {
    (new.centre - old.centre).abs() > 12
        || (new.spring_coeff - old.spring_coeff).abs() > 25
        || (new.spring_sat - old.spring_sat).abs() > 15
        || (new.damper - old.damper).abs() > 40
        || (new.friction - old.friction).abs() > 40
        || (new.sine - old.sine).abs() > 20
        || (new.sine == 0) != (old.sine == 0)
        || (new.spring_sat == 0) != (old.spring_sat == 0)
}

static FORCE_TARGETS: Mutex<Targets> = Mutex::new(Targets::ZERO);
/// A knock to play (f32 bits, the strongest since the last output step).
static PENDING_KNOCK: AtomicU32 = AtomicU32::new(0);
static OUTPUT_STARTED: AtomicBool = AtomicBool::new(false);

/// The output thread: 100 times a second it eases the effects towards the latest targets, reading
/// the wheel's position fresh each time. When game ticks stop it lets every force fade to zero.
fn start_output() {
    if OUTPUT_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = std::thread::Builder::new().name("stuur-ffb output".into()).spawn(|| {
        let mut shaper = Shaper::default();
        let mut sent: Option<Output> = None;
        let mut last = Instant::now();
        let mut checked_ms = 0u64;
        loop {
            std::thread::sleep(Duration::from_millis(10));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                let Some(sdl) = SDL.get() else { return };
                let now = Instant::now();
                let dt = now.duration_since(last).as_secs_f32().clamp(0.001, 0.05);
                last = now;
                if FFB_OPENED_MS.load(Ordering::Relaxed) == 0 {
                    shaper = Shaper::default();
                    sent = None;
                    return;
                }
                let idle = now_ms().saturating_sub(LAST_TICK_MS.load(Ordering::Relaxed));
                let stalled = idle > 600 || DISABLED.load(Ordering::Relaxed);
                if stalled && !STALLED.swap(true, Ordering::Relaxed) {
                    log("no script tick for 0.6 s: forces fade to zero");
                }
                let targets = if stalled { Targets::ZERO } else { FORCE_TARGETS.lock().map(|t| *t).unwrap_or(Targets::ZERO) };
                let x = match current_map().and_then(|m| m.targets[T_LEFTX]) {
                    Some((device, src)) => {
                        let joy = device_joy(device);
                        if joy.is_null() { 0.0 } else { read_source(sdl, device, joy, src).unwrap_or(0.0).clamp(-1.0, 1.0) }
                    }
                    None => 0.0,
                };
                let out = shaper.step(&targets, x, dt);
                let knock = f32::from_bits(PENDING_KNOCK.swap(0, Ordering::Relaxed));
                let send = sent.map_or(true, |s| significant(&out, &s));
                let check = now_ms() >= checked_ms + 100;
                if !send && !check && knock <= 0.0 {
                    return;
                }
                let Ok(mut guard) = WHEEL.lock() else { return };
                let Some(wheel) = guard.as_mut() else { return };
                let _sdl_lock = SdlLock::new(sdl);
                if check {
                    checked_ms = now_ms();
                    wheel.ensure_running();
                }
                if send {
                    wheel.apply(out);
                    sent = Some(out);
                }
                if knock > 0.0 {
                    let hr = wheel.knock((clamp01(knock) * DI_NOMINAL_MAX as f32) as i32);
                    if hr < 0 {
                        log(&format!("knock refused (DirectInput error 0x{:08x})", hr as u32));
                    }
                }
            }));
            if result.is_err() {
                log("internal error in the force feedback output: it stops for this session");
                return;
            }
        }
    });
}

// ------------------------------------------------------------------ the manager thread

/// Runs from the moment the plugin loads, independent of game script ticks: it publishes the
/// settings and the mapping, opens the wheel, makes its force feedback effects and adds the
/// virtual pad as soon as VODKA has SDL's joystick system up.
struct Manager {
    config_checked_ms: u64,
    config_mtime: Option<SystemTime>,
    map_checked_ms: u64,
    map_mtime: Option<SystemTime>,
    sdl_ready_ms: Option<u64>,
    last_note: String,
    legacy: bool,
    wheel_guid: SdlGuid,
    ffb_retry_ms: u64,
    /// The mapping the devices were opened for; a new mapping reopens them.
    opened_for: Option<Arc<InputMap>>,
}

static CONFIG: Mutex<Option<Config>> = Mutex::new(None);

fn current_config() -> Config {
    CONFIG.lock().ok().and_then(|c| *c).unwrap_or_default()
}

impl Manager {
    fn new() -> Self {
        Manager {
            config_checked_ms: 0,
            config_mtime: None,
            map_checked_ms: 0,
            map_mtime: None,
            sdl_ready_ms: None,
            last_note: String::new(),
            legacy: false,
            wheel_guid: SdlGuid { data: [0; 16] },
            ffb_retry_ms: 0,
            opened_for: None,
        }
    }

    /// Closes one mapping device (`Some(i)`) or all of them; the wheel's force feedback goes with it.
    unsafe fn close_device(&mut self, sdl: &Sdl, which: Option<usize>) {
        let wheel = self.opened_for.as_ref().map_or(0, |m| m.wheel());
        for i in 0..MAX_DEVICES {
            if which.is_some_and(|w| w != i) {
                continue;
            }
            let joy = DEV_JOY[i].swap(std::ptr::null_mut(), Ordering::AcqRel);
            if i == wheel || which.is_none() {
                FFB_OPENED_MS.store(0, Ordering::Relaxed);
                if let Ok(mut guard) = WHEEL.lock() {
                    if let Some(mut w) = guard.take() {
                        let _sdl_lock = SdlLock::new(sdl);
                        w.release();
                    }
                }
            }
            if !joy.is_null() {
                (sdl.close_joystick)(joy);
            }
        }
    }

    fn note(&mut self, msg: String) {
        if msg != self.last_note {
            log(&msg);
            self.last_note = msg;
        }
    }

    fn reload_config(&mut self) {
        let now = now_ms();
        if self.config_checked_ms != 0 && now < self.config_checked_ms + 1000 {
            return;
        }
        self.config_checked_ms = now.max(1);
        let Some(path) = stuur_dir().map(|d| d.join("ffb.ini")) else { return };
        if !path.exists() {
            let _ = fs::write(&path, DEFAULT_INI);
        }
        let mtime = fs::metadata(&path).and_then(|m| m.modified()).ok();
        if mtime.is_some() && mtime == self.config_mtime {
            return;
        }
        let Ok(text) = fs::read_to_string(&path) else { return };
        let c = parse_config(&text);
        self.config_mtime = mtime;
        STEER_ADZ.store(c.steer_anti_deadzone.to_bits(), Ordering::Relaxed);
        STEER_GAIN.store(c.steer_gain.to_bits(), Ordering::Relaxed);
        PEDAL_ADZ.store(c.pedal_anti_deadzone.to_bits(), Ordering::Relaxed);
        if let Ok(mut g) = CONFIG.lock() {
            *g = Some(c);
        }
        log(&format!(
            "settings: steer_anti_deadzone={:.2} steer_gain={:.2} pedal_anti_deadzone={:.2} | enabled={} strength={:.2} cornering={:.2} grip_peak_deg={:.1} scrub={:.2} road_bumps={:.2} collisions={:.2} game_rumble={:.2} damping={:.2} friction={:.2} slip_center={:.2}",
            c.steer_anti_deadzone, c.steer_gain, c.pedal_anti_deadzone, c.enabled, c.strength, c.cornering, c.grip_peak_deg,
            c.scrub, c.road_bumps, c.collisions, c.game_rumble, c.damping, c.friction, c.slip_center
        ));
    }

    fn reload_mapping(&mut self) {
        let now = now_ms();
        if self.map_checked_ms != 0 && now < self.map_checked_ms + 2000 {
            return;
        }
        self.map_checked_ms = now.max(1);
        let Some(path) = stuur_dir().map(|d| d.join("mapping.txt")) else { return };
        let mtime = fs::metadata(&path).and_then(|m| m.modified()).ok();
        if mtime.is_none() || mtime == self.map_mtime {
            return;
        }
        self.map_mtime = mtime;
        let map = fs::read_to_string(&path).ok().and_then(|t| parse_mapping(&t));
        match &map {
            Some(m) => log(&format!(
                "mapping: {} device(s) [{}], steering {:?}, gas {:?}, brake {:?}",
                m.devices.len(),
                m.devices.iter().map(|d| format!("{} ({} id)", d.name, d.guids.len())).collect::<Vec<_>>().join(", "),
                m.targets[T_LEFTX],
                m.targets[T_LT + 1],
                m.targets[T_LT]
            )),
            None => log("stuur\\mapping.txt has no usable steering (leftx) binding: run stuur-instellen.ps1"),
        }
        if let Ok(mut g) = INPUT.write() {
            *g = map.map(Arc::new);
        }
    }

    unsafe fn step(&mut self) {
        self.reload_config();
        self.reload_mapping();
        let sdl = match SDL.get() {
            Some(s) => *s,
            None => match load_sdl() {
                Some(s) => {
                    let _ = SDL.set(s);
                    log("SDL3.dll found");
                    s
                }
                None => return,
            },
        };
        if (sdl.was_init)(SDL_INIT_JOYSTICK) == 0 {
            return;
        }
        // Give VODKA a moment to finish setting up its own controllers.
        let now = now_ms();
        if now < *self.sdl_ready_ms.get_or_insert(now) + 1500 {
            return;
        }
        start_output();
        let Some(map) = current_map() else {
            self.note("waiting for stuur\\mapping.txt (run stuur-instellen.ps1)".into());
            return;
        };

        // A changed mapping: start over with its devices.
        if self.opened_for.as_ref().is_some_and(|m| !Arc::ptr_eq(m, &map)) {
            log("mapping changed: reopening the devices");
            self.close_device(&sdl, None);
        }
        self.opened_for = Some(map.clone());
        let wheel = map.wheel();

        // The devices themselves.
        for (i, spec) in map.devices.iter().enumerate() {
            let joy = device_joy(i);
            if !joy.is_null() && !(sdl.joystick_connected)(joy) {
                log(&format!("\"{}\" disconnected", spec.name));
                self.close_device(&sdl, Some(i));
            }
            if !device_joy(i).is_null() {
                continue;
            }
            match find_device(&sdl, spec) {
                Ok((j, id, guid, buttons)) => {
                    AXIS_SEEN[i].store(0, Ordering::Relaxed);
                    DEV_JOY[i].store(j, Ordering::Release);
                    log(&format!("\"{}\" found: {buttons} buttons, id {}", spec.name, guid_hex(&guid)));
                    if i == wheel {
                        self.legacy = (sdl.is_gamepad)(id);
                        self.wheel_guid = guid;
                        self.ffb_retry_ms = 0;
                        if self.legacy {
                            log("WARNING: the wheel is also an SDL gamepad (SDL_GAMECONTROLLERCONFIG is set, e.g. by an old \"Start VODKA met stuur.cmd\"). No virtual pad: no steering curve, and the game's rumble keeps resetting the force feedback. Start VODKA with the normal launcher.");
                        }
                    }
                }
                Err(e) => self.note(format!("waiting: {e}")),
            }
        }
        let joy = device_joy(wheel);
        if joy.is_null() {
            return;
        }

        // Its force feedback.
        if FFB_OPENED_MS.load(Ordering::Relaxed) == 0 && now >= self.ffb_retry_ms {
            self.ffb_retry_ms = now + 5000;
            let result = match WHEEL.lock() {
                Ok(mut guard) => {
                    let made = {
                        let _sdl_lock = SdlLock::new(&sdl);
                        create_ffb(joy, &self.wheel_guid)
                    };
                    made.map(|w| {
                        *guard = Some(w);
                    })
                }
                Err(_) => Err("internal lock error".to_string()),
            };
            match result {
                Ok(()) => FFB_OPENED_MS.store(now_ms().max(1), Ordering::Relaxed),
                Err(e) => self.note(format!("no force feedback (retrying every 5 s): {e}")),
            }
        }

        // The virtual pad the game drives with.
        if !self.legacy && VPAD_JOY.load(Ordering::Acquire).is_null() {
            match attach_vpad(&sdl) {
                Ok(id) => log(&format!("virtual pad \"Stuur (FFB)\" added (SDL id {id})")),
                Err(e) => self.note(format!("could not add the virtual pad: {e}")),
            }
        }
    }
}

fn start_manager() {
    let _ = std::thread::Builder::new().name("stuur-ffb manager".into()).spawn(|| {
        let mut manager = Manager::new();
        loop {
            std::thread::sleep(Duration::from_millis(250));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { manager.step() }));
            if result.is_err() {
                log("internal error in the wheel manager: it stops for this session");
                return;
            }
        }
    });
}

// ------------------------------------------------------------------ settings

#[derive(Clone, Copy, Debug)]
struct Config {
    steer_anti_deadzone: f32,
    steer_gain: f32,
    pedal_anti_deadzone: f32,
    enabled: bool,
    strength: f32,
    damping: f32,
    friction: f32,
    road_bumps: f32,
    collisions: f32,
    game_rumble: f32,
    cornering: f32,
    scrub: f32,
    road_detail: f32,
    road_texture: f32,
    grip_peak_deg: f32,
    slip_center: f32,
    standstill: f32,
    on_foot: f32,
    steer_lock_deg: f32,
    log_telemetry: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            steer_anti_deadzone: 0.22,
            steer_gain: 1.0,
            pedal_anti_deadzone: 0.0,
            enabled: true,
            strength: 0.35,
            damping: 0.3,
            friction: 0.1,
            road_bumps: 0.6,
            collisions: 0.7,
            game_rumble: 0.5,
            cornering: 0.6,
            scrub: 0.4,
            road_detail: 0.6,
            road_texture: 0.3,
            grip_peak_deg: 7.0,
            slip_center: 1.0,
            standstill: 0.10,
            on_foot: 0.08,
            steer_lock_deg: 35.0,
            log_telemetry: true,
        }
    }
}

const DEFAULT_INI: &str = "\
# Wheel and force feedback for VODKA. Changes are picked up within a second, also while driving.
# Strengths are 0.0 - 1.0. The FF setting of the wheel base itself still applies on top.

# ---------------------------------------------------------------- steering

# The game ignores the first ~21% of the stick. This lifts every wheel movement past that.
# Car does not react to small wheel movements: raise it (0.24). Car darts around the centre: lower it (0.20).
steer_anti_deadzone = 0.22

# Steering for the game per unit of wheel movement (1.0 = equal, higher = quicker).
# Better: lower the rotation (SEN / degrees of rotation) on the wheel base, e.g. 360-540: the force feedback then stays right.
steer_gain = 1.0

# The same for throttle and brake (0 = off). Only needed if a pedal reacts late.
pedal_anti_deadzone = 0.0

# ---------------------------------------------------------------- force feedback

enabled = 1

# Overall strength. All forces below scale with it.
strength = 0.35

# Weight in corners: grows with the sideways g-force, goes lighter when the front tyres start to slide.
cornering = 0.6

# Front tyre slip angle (degrees) at which grip peaks. Lower = the wheel goes light earlier when understeering.
grip_peak_deg = 7

# Vibration of scrubbing front tyres when understeering.
scrub = 0.4

# Road detail: small kicks and buzz from the car rolling and pitching over the road surface.
road_detail = 0.6

# A faint, steady road feel that grows with speed. 0 = off.
road_texture = 0.3

# Knocks in the wheel on bumps/landings and in crashes.
road_bumps = 0.6
collisions = 0.7

# The game's own controller vibration (engine, surface, impacts) on the wheel. 0 = off.
game_rumble = 0.5

# Steering weight and calm (higher = heavier, slower), and a little friction.
damping = 0.3
friction = 0.1

# How much the wheel follows the direction the front wheels travel (countersteer in a slide). 0 = centring only.
slip_center = 1.0

# Centring at a standstill and on foot (part of strength).
standstill = 0.10
on_foot = 0.08

# Maximum front wheel angle in degrees, if the game does not report it.
steer_lock_deg = 35

# Driving data in ffb.log (useful for tuning).
log_telemetry = 1
";

fn parse_config(text: &str) -> Config {
    let mut c = Config::default();
    for line in text.lines() {
        let line = line.split(['#', ';']).next().unwrap_or("").trim();
        let Some((k, v)) = line.split_once('=') else { continue };
        let Ok(v) = v.trim().parse::<f32>() else { continue };
        if !v.is_finite() {
            continue;
        }
        match k.trim() {
            "steer_anti_deadzone" => c.steer_anti_deadzone = v.clamp(0.0, 0.5),
            "steer_gain" => c.steer_gain = v.clamp(0.5, 3.0),
            "pedal_anti_deadzone" => c.pedal_anti_deadzone = v.clamp(0.0, 0.5),
            "enabled" => c.enabled = v != 0.0,
            "strength" => c.strength = clamp01(v),
            "damping" => c.damping = clamp01(v),
            "friction" => c.friction = clamp01(v),
            "road_bumps" => c.road_bumps = clamp01(v),
            "collisions" => c.collisions = clamp01(v),
            "game_rumble" => c.game_rumble = clamp01(v),
            "cornering" => c.cornering = clamp01(v),
            "scrub" => c.scrub = clamp01(v),
            "road_detail" => c.road_detail = clamp01(v),
            "road_texture" => c.road_texture = clamp01(v),
            "grip_peak_deg" => c.grip_peak_deg = v.clamp(2.0, 20.0),
            "slip_center" => c.slip_center = clamp01(v),
            "standstill" => c.standstill = clamp01(v),
            "on_foot" => c.on_foot = clamp01(v),
            "steer_lock_deg" => c.steer_lock_deg = v.clamp(10.0, 60.0),
            "log_telemetry" => c.log_telemetry = v != 0.0,
            _ => {}
        }
    }
    c
}

fn clamp01(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}

// ------------------------------------------------------------------ the model

#[derive(Clone, Copy, PartialEq, Debug)]
enum V3Layout {
    Unknown,
    Slots,  // x, y, z each in the low half of its own slot
    Packed, // x, y in slot 0, z in slot 1
}

fn v3(layout: V3Layout, r: &[u64; 4]) -> [f32; 3] {
    match layout {
        V3Layout::Packed => [f32_slot(r[0]), f32_slot(r[0] >> 32), f32_slot(r[1])],
        _ => [f32_slot(r[0]), f32_slot(r[1]), f32_slot(r[2])],
    }
}

fn norm(v: [f32; 3]) -> f32 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

fn smoothstep(x: f32, lo: f32, hi: f32) -> f32 {
    let t = clamp01((x - lo) / (hi - lo));
    t * t * (3.0 - 2.0 * t)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Moves `current` towards `target` with time constant `tau` seconds.
fn ease(current: f32, target: f32, dt: f32, tau: f32) -> f32 {
    current + (target - current) * (1.0 - (-dt / tau).exp())
}

/// What the car does this tick, as the force model sees it.
#[derive(Clone, Copy, Default, Debug)]
struct Frame {
    in_vehicle: bool,
    /// m/s
    speed: f32,
    /// Velocity in the car's frame, m/s: right, forwards, up.
    v_right: f32,
    v_fwd: f32,
    v_up: f32,
    vectors: bool,
    in_air: bool,
    /// The game's front wheel angle, degrees, left-positive.
    steer_deg: f32,
    /// The wheel's position, -1 (left) .. 1 (right).
    x: f32,
    dt: f32,
    resumed: bool,
    /// 0..1 soft start after the effects were made.
    fade: f32,
    now: u64,
    rumble_level: f32,
    /// The body's rotation rate (rad/s, as the game gives it) and its forward vector.
    rot: [f32; 3],
    fwd: [f32; 3],
}

struct Forces {
    targets: Targets,
    /// Strength of a knock to play now (0: none).
    knock: f32,
    a_lat: f32,
    alpha_front: f32,
    grip: f32,
    slide: f32,
    texture: f32,
}

struct State {
    last: Instant,
    layout: V3Layout,
    layout_votes: (u32, u32),
    in_vehicle: bool,
    prev_forward: Option<[f32; 2]>,
    prev_speed: f32,
    prev_up: f32,
    yaw_rate: f32,
    lock_deg: f32,
    steer_native_ok: bool,
    steer_max_abs: f32,
    sign_corr: f32,
    sign: f32,
    center: f32,
    fmax: f32,
    slope: f32,
    air: f32,
    corner: f32,
    yaw_corr: f32,
    yaw_trusted: bool,
    yaw_warned: bool,
    sign_locked: bool,
    a_long: f32,
    prev_v_fwd: f32,
    was_in_air: bool,
    air_v_up: f32,
    last_knock_ms: u64,
    last_knock: f32,
    knocks: u32,
    rumble_peak: f32,
    prev_roll: f32,
    prev_pitch: f32,
    detail_peak: f32,
    next_report_ms: u64,
    raw_logged: u32,
    ticks: u64,
}

impl State {
    fn new() -> Self {
        State {
            last: Instant::now(),
            layout: V3Layout::Unknown,
            layout_votes: (0, 0),
            in_vehicle: false,
            prev_forward: None,
            prev_speed: 0.0,
            prev_up: 0.0,
            yaw_rate: 0.0,
            lock_deg: 35.0,
            steer_native_ok: false,
            steer_max_abs: 0.0,
            sign_corr: 0.0,
            sign: 0.0,
            center: 0.0,
            fmax: 0.0,
            slope: 0.0,
            air: 0.0,
            corner: 0.0,
            yaw_corr: 0.0,
            yaw_trusted: false,
            yaw_warned: false,
            sign_locked: false,
            a_long: 0.0,
            prev_v_fwd: 0.0,
            was_in_air: false,
            air_v_up: 0.0,
            last_knock_ms: 0,
            last_knock: 0.0,
            knocks: 0,
            rumble_peak: 0.0,
            prev_roll: 0.0,
            prev_pitch: 0.0,
            detail_peak: 0.0,
            next_report_ms: 0,
            raw_logged: 0,
            ticks: 0,
        }
    }

    unsafe fn tick(&mut self, vice: &Vice) {
        self.ticks += 1;
        let now = Instant::now();
        let elapsed = now.duration_since(self.last).as_secs_f32();
        let dt = elapsed.clamp(0.004, 0.1);
        self.last = now;
        // After a pause or a stall the previous sample is too old to difference against.
        let resumed = elapsed > 0.25;
        if resumed {
            self.prev_forward = None;
            self.yaw_rate = 0.0;
        }
        LAST_TICK_MS.store(now_ms(), Ordering::Relaxed);
        if STALLED.swap(false, Ordering::Relaxed) {
            log("script ticks are back");
        }
        let cfg = current_config();

        // The manager thread opens the wheel and its effects; nothing to do until it has.
        let Some(sdl) = SDL.get().copied() else { return };
        let opened_ms = FFB_OPENED_MS.load(Ordering::Relaxed);
        let Some((wheel_dev, steer_src)) = current_map().and_then(|m| m.targets[T_LEFTX]) else { return };
        let joy = device_joy(wheel_dev);
        if opened_ms == 0 || joy.is_null() {
            return;
        }
        let x = read_source(&sdl, wheel_dev, joy, steer_src).unwrap_or(0.0).clamp(-1.0, 1.0);

        // ---- what the car is doing
        let ped = native(vice, PLAYER_PED_ID, &[]);
        let veh = if ped[0] | ped[1] != 0 { native(vice, GET_VEHICLE_PED_IS_USING, &[ped[0], ped[1], 0]) } else { [0; 4] };
        let in_vehicle = veh[0] | veh[1] != 0;
        if in_vehicle != self.in_vehicle {
            self.in_vehicle = in_vehicle;
            self.prev_forward = None;
            self.prev_speed = 0.0;
            self.prev_up = 0.0;
            self.yaw_rate = 0.0;
            self.corner = 0.0;
            self.prev_v_fwd = 0.0;
            self.a_long = 0.0;
            self.was_in_air = false;
            self.lock_deg = cfg.steer_lock_deg;
            self.steer_native_ok = false;
            self.steer_max_abs = 0.0;
            self.next_report_ms = 0;
        }

        let mut speed = 0.0f32;
        let mut v_right = 0.0f32;
        let mut v_fwd = 0.0f32;
        let mut v_up = 0.0f32;
        let mut vectors = false;
        let mut in_air = false;
        let mut steer_deg = 0.0f32;
        let mut rot = [0.0f32; 3];
        let mut fwd = [0.0f32, 1.0, 0.0];

        if in_vehicle {
            let h = [veh[0], veh[1]];
            let s = f32_slot(native(vice, GET_ENTITY_SPEED, &h)[0]);
            if s.is_finite() && (0.0..200.0).contains(&s) {
                speed = s;
            }
            let fwd_raw = native(vice, GET_ENTITY_FORWARD_VECTOR, &h);
            let vel_raw = native(vice, GET_ENTITY_SPEED_VECTOR, &[h[0], h[1], 1]);
            let rot_raw = native(vice, GET_ENTITY_ROTATION_VELOCITY, &h);
            in_air = native(vice, IS_ENTITY_IN_AIR, &h)[0] & 0xFF != 0;
            let st = f32_slot(native(vice, GET_VEHICLE_STEERING_ANGLE, &h)[0]);
            if self.raw_logged < 3 {
                self.raw_logged += 1;
                log(&format!(
                    "raw natives: speed={s:.2} forward={:016x?} speed_vector={:016x?} rotation={:016x?} steering={st:.3} in_air={in_air}",
                    &fwd_raw[..3],
                    &vel_raw[..3],
                    &rot_raw[..3]
                ));
            }

            // A forward vector has length 1, which tells the two possible result layouts apart.
            if self.layout == V3Layout::Unknown {
                let a = norm(v3(V3Layout::Slots, &fwd_raw));
                let b = norm(v3(V3Layout::Packed, &fwd_raw));
                // One float per slot leaves the upper half of each slot empty; packed floats fill it.
                let upper_empty = fwd_raw[0] >> 32 == 0 && fwd_raw[1] >> 32 == 0;
                if upper_empty && (a - 1.0).abs() < 0.03 {
                    self.layout_votes.0 += 1;
                } else if !upper_empty && (b - 1.0).abs() < 0.03 {
                    self.layout_votes.1 += 1;
                }
                if self.layout_votes.0 >= 20 {
                    self.layout = V3Layout::Slots;
                } else if self.layout_votes.1 >= 20 {
                    self.layout = V3Layout::Packed;
                }
                if self.layout != V3Layout::Unknown {
                    log(&format!("vector results use the {:?} layout", self.layout));
                }
            }
            if self.layout != V3Layout::Unknown {
                let f = v3(self.layout, &fwd_raw);
                let v = v3(self.layout, &vel_raw);
                let flat = (f[0] * f[0] + f[1] * f[1]).sqrt();
                let ok = f.iter().chain(v.iter()).all(|c| c.is_finite())
                    && (norm(f) - 1.0).abs() < 0.05
                    && (norm(v) - speed).abs() < 0.25 * speed + 1.0;
                if ok && flat > 0.3 {
                    vectors = true;
                    v_right = v[0];
                    v_fwd = v[1];
                    v_up = v[2];
                    fwd = f;
                    let r = v3(self.layout, &rot_raw);
                    if r.iter().all(|c| c.is_finite() && c.abs() < 50.0) {
                        rot = r;
                    }
                    let fx = f[0] / flat;
                    let fy = f[1] / flat;
                    if let Some([px, py]) = self.prev_forward {
                        // Positive = counter-clockwise seen from above = turning left.
                        let turn = (px * fy - py * fx).atan2(px * fx + py * fy);
                        self.yaw_rate = ease(self.yaw_rate, turn / dt, dt, 0.06);
                    }
                    self.prev_forward = Some([fx, fy]);
                }
            }
            if !vectors {
                self.prev_forward = None;
                self.yaw_rate = 0.0;
                v_fwd = speed;
            }

            // The game's own front wheel angle, when the native answers sensibly.
            if st.is_finite() && st.abs() < 90.0 {
                self.steer_max_abs = self.steer_max_abs.max(st.abs());
                // Some builds answer in radians: the largest angle then never passes ~1.
                let deg = if self.steer_max_abs > 1.5 { st } else { st.to_degrees() };
                steer_deg = deg;
                if x.abs() > 0.15 && deg.abs() > 1.0 {
                    let ratio = (deg.abs() / x.abs()).clamp(8.0, 55.0);
                    self.lock_deg = ease(self.lock_deg, ratio, dt, 1.0);
                    self.steer_native_ok = true;
                }
            }
            if !self.steer_native_ok {
                // GTA-style steering: less lock at speed.
                self.lock_deg = cfg.steer_lock_deg / (1.0 + speed / 40.0);
            }
        }

        // ---- forces
        let frame = Frame {
            in_vehicle,
            speed,
            v_right,
            v_fwd,
            v_up,
            vectors,
            in_air,
            steer_deg,
            x,
            dt,
            resumed,
            fade: clamp01(now_ms().saturating_sub(opened_ms) as f32 / 2000.0),
            now: now_ms(),
            rumble_level: RUMBLE.load(Ordering::Relaxed) as f32 / 65535.0,
            rot,
            fwd,
        };
        let Forces { targets, knock, a_lat, alpha_front, grip, slide, texture } = self.forces(&cfg, &frame);
        if let Ok(mut t) = FORCE_TARGETS.lock() {
            *t = targets;
        }
        if knock > 0.0 {
            // Positive floats keep their order as bits, so the strongest pending knock wins.
            let k = clamp01(knock * (0.4 + cfg.strength).min(1.0));
            PENDING_KNOCK.fetch_max(k.to_bits(), Ordering::Relaxed);
        }
        let _ = &sdl;

        let period = if in_vehicle { 2000 } else { 10_000 };
        if cfg.log_telemetry && now_ms() >= self.next_report_ms {
            self.next_report_ms = now_ms() + period;
            log(&format!(
                "veh={in_vehicle} speed={:.1} km/h x={x:+.3} game={:+.3} steer={steer_deg:+.1} lock={:.0} | alat={:+.1} alpha={alpha_front:+.1} grip={grip:.2} corner={:+.2} centre={:+.2} fmax={:.2} slope={:.1} slide={slide:.2} air={:.2} tex={texture:.2} knocks={} detail={:.3} rumble_peak={:.2} along={:+.1} | fwd={v_fwd:+.1} right={v_right:+.1} yaw={:+.2} sign={:+.0} vectors={vectors} dt={:.0} ms",
                speed * 3.6,
                load_f32(&STEER_OUT),
                self.lock_deg,
                a_lat / 9.81,
                self.corner,
                self.center,
                self.fmax,
                self.slope,
                self.air,
                self.knocks,
                self.detail_peak,
                self.rumble_peak,
                self.a_long,
                self.yaw_rate,
                self.sign,
                dt * 1000.0
            ));
            self.knocks = 0;
            self.rumble_peak = 0.0;
            self.detail_peak = 0.0;
        }
    }

    /// The force feedback for one tick, from what the car is doing. No game or device calls in
    /// here, so it can be tested on its own.
    fn forces(&mut self, cfg: &Config, f: &Frame) -> Forces {
        let Frame { in_vehicle, speed, v_right, v_fwd, v_up, vectors, in_air, steer_deg, x, dt, resumed, fade, now, rumble_level, rot, fwd } = *f;
        let mut kick = 0.0f32;
        let mut fmax_target = 0.0f32;
        let mut d_peak = 0.5f32;
        let mut center_target = 0.0f32;
        let mut corner_target = 0.0f32;
        let mut damper = 0.0f32;
        let mut friction = 0.0f32;
        let mut slide = 0.0f32;
        let mut trust = 0.0f32;
        let mut texture = 0.0f32;
        let mut knock = 0.0f32;
        let mut a_lat = 0.0f32;
        let mut alpha_front = 0.0f32;
        let mut grip = 1.0f32;
        let g = 1.0 - (-speed / 9.0).exp();

        if !cfg.enabled {
        } else if !in_vehicle {
            fmax_target = cfg.strength * cfg.on_foot;
            d_peak = 0.5;
            damper = 0.3 * cfg.damping;
            friction = 0.5 * cfg.friction;
        } else {
            // Caster: once the car rolls the wheel wants back to straight, more so with speed.
            let rolling = smoothstep(speed, 0.5, 4.0);
            fmax_target = cfg.strength * lerp(lerp(cfg.standstill, 0.6, rolling), 1.0, g);
            if resumed {
                self.prev_speed = speed;
                self.prev_up = v_up;
                self.prev_v_fwd = v_fwd;
            }

            // Where the front wheels are actually heading, as a wheel position.
            let front_right = v_right - 1.4 * self.yaw_rate;
            let beta_front = front_right.atan2(v_fwd.abs().max(2.0)).to_degrees();
            // Sliding sideways: the tyres have let go, so the wheel goes light.
            if vectors && speed > 4.0 {
                let beta_body = v_right.abs().atan2(v_fwd.abs().max(2.0)).to_degrees();
                slide = smoothstep(beta_body, 7.0, 22.0);
                fmax_target *= 1.0 - 0.55 * slide;
            }
            // Clean driving: rolling forwards, gripping, on the ground. Only then are the two
            // directions below learned, and once learned they stay for the session.
            let clean = vectors && (6.0..35.0).contains(&v_fwd) && slide < 0.15 && !in_air;

            if clean && !self.sign_locked && x.abs() > 0.08 && beta_front.abs() > 0.5 {
                // In a corner the front axle moves towards the side you steer to.
                self.sign_corr = ease(self.sign_corr, x.signum() * beta_front.clamp(-10.0, 10.0), dt, 4.0);
                if self.sign_corr.abs() > 0.5 {
                    self.sign = self.sign_corr.signum();
                    self.sign_locked = true;
                    log(&format!("slip direction learned: sign {:+.0} (score {:.2})", self.sign, self.sign_corr));
                }
            }
            if vectors && self.sign_locked && cfg.slip_center > 0.0 && v_fwd > 0.0 {
                // Only at speed: when crawling the front wheels go where they point, and following
                // them would leave nothing pulling the wheel back.
                trust = smoothstep(speed, 6.0, 16.0) * cfg.slip_center;
                // Caster keeps a little pull towards straight even when the wheel follows the slip.
                center_target = (self.sign * beta_front / self.lock_deg).clamp(-0.6, 0.6) * trust * 0.85;
            }
            self.air = ease(self.air, if in_air { 1.0 } else { 0.0 }, dt, 0.08);
            fmax_target *= 1.0 - 0.85 * self.air;
            if v_fwd < -1.0 {
                fmax_target *= 0.6;
            }

            // Wheel travel from the centre at which the centring spring reaches full force.
            let peak_angle = lerp(0.55, 0.38, g);
            let peak_slip = (7.0 / self.lock_deg).clamp(0.12, 0.5);
            d_peak = lerp(peak_angle, peak_slip, clamp01(trust)).max(0.08);

            if vectors && v_fwd > 3.0 {
                // Front tyre slip: where the front wheels point minus where the front axle goes.
                // Both right-positive; the game's wheel angle is left-positive.
                alpha_front = -steer_deg - beta_front;
                let peak = cfg.grip_peak_deg;
                grip = 1.0 - 0.65 * smoothstep(alpha_front.abs(), peak, 2.2 * peak);

                // Cornering load. Turning the wheel right must turn the car right (yaw clockwise);
                // the load only goes on the wheel once that has been seen, so a mirrored axis can
                // never pull the wheel into the corner.
                a_lat = v_fwd * self.yaw_rate; // m/s², towards the left
                if clean && !self.yaw_trusted && x.abs() > 0.05 && self.yaw_rate.abs() > 0.05 {
                    self.yaw_corr = ease(self.yaw_corr, -x.signum() * self.yaw_rate.signum(), dt, 2.0);
                    if self.yaw_corr > 0.5 {
                        self.yaw_trusted = true;
                        log(&format!("cornering load on (turn direction score {:+.2})", self.yaw_corr));
                    } else if self.yaw_corr < -0.5 && !self.yaw_warned {
                        self.yaw_warned = true;
                        log("WARNING: the car turns against the wheel; cornering load stays off (is the steering axis inverted in mapping.txt?)");
                    }
                }
                if self.yaw_trusted {
                    // Positive pushes the wheel to the right: towards straight in a left turn.
                    let load = (a_lat / (0.8 * 9.81)).clamp(-1.0, 1.0);
                    corner_target = cfg.cornering * cfg.strength * load * grip * (1.0 - 0.55 * slide) * (1.0 - 0.85 * self.air);
                }
                // The centring goes lighter too when the fronts let go.
                fmax_target *= lerp(1.0, grip, 0.6);
                // Scrubbing fronts.
                let understeer = smoothstep(alpha_front.abs(), cfg.grip_peak_deg * 0.9, cfg.grip_peak_deg * 1.8);
                texture = texture.max(cfg.scrub * 0.35 * understeer * smoothstep(speed, 5.0, 12.0));
            }

            // Braking puts weight on the front wheels, accelerating takes it off.
            let a_long_now = (v_fwd - self.prev_v_fwd) / dt;
            self.a_long = ease(self.a_long, a_long_now.clamp(-15.0, 15.0), dt, 0.15);
            fmax_target *= 1.0 + 0.25 * clamp01(-self.a_long / 6.0) - 0.1 * clamp01(self.a_long / 4.0);

            // Light once rolling: the centring has to beat damper and friction to bring the wheel back.
            damper = cfg.damping * lerp(0.45, 0.6, g);
            friction = cfg.friction * lerp(1.0, 0.15, rolling) * lerp(1.0, 0.3, g);

            // Knocks: bumps, landings and crashes.
            if vectors {
                let a_up = (v_up - self.prev_up) / dt;
                if a_up.abs() > 4.0 && !in_air {
                    knock = knock.max(cfg.road_bumps * 0.8 * clamp01((a_up.abs() - 4.0) / 40.0));
                }
                if in_air {
                    self.air_v_up = self.air_v_up.min(v_up);
                } else if self.was_in_air {
                    knock = knock.max(cfg.road_bumps * clamp01(-self.air_v_up / 5.0));
                    self.air_v_up = 0.0;
                }
            }
            let drop = self.prev_speed - speed;
            if drop > 2.5 {
                knock = knock.max(cfg.collisions * clamp01(drop / 10.0));
            }
            self.was_in_air = in_air;

            // Road detail from the body's motion: rolling, pitching and heaving over the surface.
            // Roll gives small kicks in the wheel, pitch and heave a short buzz.
            let flat = (fwd[0] * fwd[0] + fwd[1] * fwd[1]).sqrt().max(1e-3);
            let (fx, fy) = (fwd[0] / flat, fwd[1] / flat);
            let roll = rot[0] * fx + rot[1] * fy;
            let pitch = rot[0] * fy - rot[1] * fx;
            if resumed || !vectors {
                self.prev_roll = roll;
                self.prev_pitch = pitch;
            }
            let roll_acc = (roll - self.prev_roll) / dt;
            let pitch_acc = (pitch - self.prev_pitch) / dt;
            let heave_acc = (v_up - self.prev_up) / dt;
            self.prev_roll = roll;
            self.prev_pitch = pitch;
            if vectors && !in_air && speed > 1.0 {
                let rolling_detail = smoothstep(speed, 1.0, 8.0);
                kick = cfg.road_detail * 0.02 * (roll_acc / 8.0).tanh() * rolling_detail;
                let shake = clamp01((heave_acc.abs() - 1.5) / 25.0) + clamp01((pitch_acc.abs() - 1.0) / 20.0);
                texture = texture.max(cfg.road_detail * 0.25 * clamp01(shake) * rolling_detail);
                // A faint, steady road feel that grows with speed.
                texture += cfg.road_texture * 0.05 * smoothstep(speed, 2.0, 25.0);
                self.detail_peak = self.detail_peak.max(kick.abs());
            }

            // The game's own rumble: small levels still come through.
            texture = texture.max(cfg.game_rumble * rumble_level.powf(0.7) * 0.6);
            self.rumble_peak = self.rumble_peak.max(rumble_level);
        }
        self.prev_speed = speed;
        self.prev_up = v_up;
        self.prev_v_fwd = v_fwd;

        // Ease in after opening the wheel. The output thread smooths the rest at 100 Hz.
        self.fmax = ease(self.fmax, fmax_target * fade, dt, 0.08);
        self.slope = ease(self.slope, 1.0 / d_peak, dt, 0.10);
        self.center = center_target;
        self.corner = corner_target * fade;
        let targets = Targets {
            centre: self.center,
            corner: self.corner,
            stiffness: (self.fmax * self.slope).clamp(0.05, SPRINGS as f32),
            fmax: self.fmax,
            damper: damper * fade,
            friction: friction * fade,
            sine: texture * fade,
            slide,
            kick: kick * fade,
        };
        // A knock only when it is new: not within 80 ms of the last one unless much stronger.
        let now_ms_ = now;
        let play_knock = knock > 0.04
            && fade >= 1.0
            && (now_ms_ >= self.last_knock_ms + 80 || knock > 1.5 * self.last_knock);
        if play_knock {
            self.last_knock_ms = now_ms_;
            self.last_knock = knock;
            self.knocks += 1;
        }
        Forces {
            targets,
            knock: if play_knock { knock } else { 0.0 },
            a_lat,
            alpha_front,
            grip,
            slide,
            texture,
        }
    }
}

// ------------------------------------------------------------------ entry points

static STATE: Mutex<Option<State>> = Mutex::new(None);
static DISABLED: AtomicBool = AtomicBool::new(false);

fn run_tick(vice: &Vice) {
    if DISABLED.load(Ordering::Relaxed) {
        return;
    }
    let result = std::panic::catch_unwind(|| {
        let Ok(mut guard) = STATE.lock() else { return };
        let state = guard.get_or_insert_with(State::new);
        unsafe { state.tick(vice) };
    });
    if result.is_err() {
        DISABLED.store(true, Ordering::Relaxed);
        log("internal error: force feedback switched off for this session (forces fade to zero)");
    }
}

static CALLBACK_HOST: AtomicBool = AtomicBool::new(false);

extern "C" fn script_main() {
    let Some(vice) = VICE.get().copied() else { return };
    if CALLBACK_HOST.load(Ordering::Relaxed) {
        // The host calls this function once per tick.
        run_tick(&vice);
        return;
    }
    log("script started");
    let mut fast_returns = 0u32;
    loop {
        run_tick(&vice);
        let before = Instant::now();
        unsafe { (vice.script_wait)(0) };
        // A fiber host only returns from the wait on the next tick. A host that instead calls this
        // function once per tick returns at once: hand control back rather than spin.
        if before.elapsed() < Duration::from_micros(300) {
            fast_returns += 1;
            if fast_returns >= 3 {
                CALLBACK_HOST.store(true, Ordering::Relaxed);
                log("the host calls the script once per tick (no fiber wait)");
                return;
            }
        } else {
            fast_returns = 0;
        }
    }
}

#[no_mangle]
pub unsafe extern "system" fn DllMain(module: Handle, reason: u32, _reserved: *mut c_void) -> i32 {
    const DLL_PROCESS_ATTACH: u32 = 1;
    if reason == DLL_PROCESS_ATTACH {
        MODULE.store(module, Ordering::Relaxed);
        DisableThreadLibraryCalls(module);
        START.get_or_init(Instant::now);
        match load_vice() {
            Some(vice) => {
                let _ = VICE.set(vice);
                log("stuur-ffb 0.4.2 loaded; registering script with ViceHook");
                (vice.script_register)(module, script_main);
            }
            None => log("stuur-ffb 0.4.2 loaded, but ViceHook.dll is not available: the wheel steers, force feedback stays off"),
        }
        // The wheel input does not need game scripts: it starts as soon as VODKA has SDL up.
        start_manager();
    }
    1
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn struct_layout_matches_directinput() {
        assert_eq!(std::mem::size_of::<DiEffect>(), 80);
        assert_eq!(std::mem::offset_of!(DiEffect, axes), 32);
        assert_eq!(std::mem::offset_of!(DiEffect, params_size), 56);
        assert_eq!(std::mem::offset_of!(DiEffect, params), 64);
        assert_eq!(std::mem::offset_of!(DiEffect, start_delay), 72);
        assert_eq!(std::mem::size_of::<DiCondition>(), 24);
        assert_eq!(std::mem::size_of::<DiPeriodic>(), 16);
        assert_eq!(std::mem::size_of::<Guid>(), 16);
        assert_eq!(std::mem::size_of::<DiEnvelope>(), 20);
        let (p, e) = di_knock(12_000);
        assert_eq!((p.magnitude, e.attack_level, e.fade_level), (10_000, 10_000, 0));
        assert_eq!(GUID_SPRING.d1, 0x13541C27);
        let c = di_condition(20_000, 5_000, -12_000);
        assert_eq!((c.positive_coefficient, c.positive_saturation, c.offset), (10_000, 5_000, -10_000));
    }

    #[test]
    fn struct_layout_matches_sdl_virtual_desc() {
        assert_eq!(std::mem::size_of::<VirtualDesc>(), 136);
        assert_eq!(std::mem::offset_of!(VirtualDesc, button_mask), 28);
        assert_eq!(std::mem::offset_of!(VirtualDesc, name), 40);
        assert_eq!(std::mem::offset_of!(VirtualDesc, update), 72);
        assert_eq!(std::mem::offset_of!(VirtualDesc, rumble), 88);
        assert_eq!(std::mem::offset_of!(VirtualDesc, cleanup), 128);
        assert_eq!(load_f32(&STEER_ADZ), 0.22);
        assert_eq!(load_f32(&STEER_GAIN), 1.0);
    }

    #[test]
    fn safe_read_refuses_unmapped_memory() {
        assert_eq!(std::mem::size_of::<MemoryInfo>(), 48);
        let value = 0x1234_5678_9abc_def0u64;
        assert_eq!(unsafe { safe_read::<u64>(&value as *const u64 as usize) }, Some(value));
        assert_eq!(unsafe { safe_read::<u64>(0) }, None);
        assert_eq!(unsafe { safe_read::<u64>(0x10) }, None);
        assert_eq!(unsafe { safe_read::<u64>(usize::MAX - 3) }, None);
    }

    #[test]
    fn config_parses_and_clamps() {
        let c = parse_config("strength = 2.5 # too high\nenabled=0\nslip_center = 0.3\nbogus = 1\nsteer_lock_deg = 5\nsteer_anti_deadzone = 0.9\nsteer_gain=0.1");
        assert_eq!(c.strength, 1.0);
        assert!(!c.enabled);
        assert_eq!(c.slip_center, 0.3);
        assert_eq!(c.steer_lock_deg, 10.0);
        assert_eq!(c.steer_anti_deadzone, 0.5);
        assert_eq!(c.steer_gain, 0.5);
        let d = parse_config(DEFAULT_INI);
        let e = Config::default();
        assert!(d.enabled);
        assert_eq!((d.strength, d.steer_anti_deadzone, d.game_rumble), (e.strength, e.steer_anti_deadzone, e.game_rumble));
    }

    #[test]
    fn vector_layouts() {
        let f = |v: f32| v.to_bits() as u64;
        let slots = [f(0.6), f(0.8), f(0.0), 0];
        assert_eq!(v3(V3Layout::Slots, &slots), [0.6, 0.8, 0.0]);
        let packed = [f(0.6) | (f(0.8) << 32), f(0.0), 0, 0];
        assert_eq!(v3(V3Layout::Packed, &packed), [0.6, 0.8, 0.0]);
    }

    #[test]
    fn mapping_from_the_wizard() {
        let text = "0300bd14b70e00002000000000000000,Stuur FANATEC Wheel,leftx:a0,righttrigger:a1~,lefttrigger:a4~,a:b0,b:b1,x:b3,y:b2,leftshoulder:b5,rightshoulder:-a5,start:b10,back:b21,leftstick:b11,rightstick:b8,dpup:h0.1,dpright:h0.2,dpdown:h0.4,dpleft:h0.8,\r\n\
                    0300bd14b70e00000400000000000000,Stuur FANATEC Wheel,leftx:a0,righttrigger:a1~,lefttrigger:a4~,a:b0,\r\n";
        // Two lines with the same bindings: one wheel in two modes. (The second line here is
        // shorter, so it counts as a second device that adds nothing new.)
        let m = parse_mapping(text).unwrap();
        assert_eq!(m.devices[0].guids, vec!["0300bd14b70e00002000000000000000"]);
        assert_eq!(m.targets[T_LEFTX], Some((0, Source::Axis { index: 0, half: 0, invert: false })));
        assert_eq!(m.targets[T_LT], Some((0, Source::Axis { index: 4, half: 0, invert: true })));
        assert_eq!(m.targets[T_LT + 1], Some((0, Source::Axis { index: 1, half: 0, invert: true })));
        assert_eq!(m.targets[0], Some((0, Source::Button(0))));
        assert_eq!(m.targets[10], Some((0, Source::Axis { index: 5, half: -1, invert: false })));
        assert_eq!(m.targets[11], Some((0, Source::Hat(0, 1))));
        assert_eq!(m.targets[14], Some((0, Source::Hat(0, 2))));
        assert_eq!(m.wheel(), 0);
        assert!(parse_mapping("abc,name,a:b0,").is_none(), "no steering binding");

        // A wheel in two modes plus pedals on their own USB connection.
        let wheel = "leftx:a0,a:b0,b:b1,dpup:h0.1,";
        let text = format!(
            "0300bd14b70e00002000000000000000,Stuur FANATEC Wheel,{wheel}\n\
             0300bd14b70e00000400000000000000,Stuur FANATEC Wheel,{wheel}\n\
             03004bd5b70e00003b18000000000000,Pedals FANATEC ClubSportPedal,righttrigger:a0~,lefttrigger:a1~,\n"
        );
        let m = parse_mapping(&text).unwrap();
        assert_eq!(m.devices.len(), 2);
        assert_eq!(m.devices[0].guids.len(), 2);
        assert_eq!(m.devices[1].name, "Pedals FANATEC ClubSportPedal");
        assert_eq!(m.targets[T_LEFTX], Some((0, Source::Axis { index: 0, half: 0, invert: false })));
        assert_eq!(m.targets[T_LT + 1], Some((1, Source::Axis { index: 0, half: 0, invert: true })));
        assert_eq!(m.targets[T_LT], Some((1, Source::Axis { index: 1, half: 0, invert: true })));
        assert_eq!(m.wheel(), 0);
    }

    #[test]
    fn steering_and_pedal_curves() {
        assert_eq!(steer_curve(0.0, 1.0, 0.22), 0.0);
        assert_eq!(steer_curve(0.001, 1.0, 0.22), 0.0);
        assert!((steer_curve(0.5, 1.0, 0.22) - 0.61).abs() < 1e-6);
        assert!((steer_curve(-0.01, 1.0, 0.22) + 0.2278).abs() < 1e-4);
        assert_eq!(steer_curve(-1.0, 1.0, 0.22), -1.0);
        assert_eq!(steer_curve(0.8, 2.0, 0.22), 1.0);
        assert_eq!(pedal_curve(0.005, 0.1), 0.0);
        assert!((pedal_curve(0.5, 0.1) - 0.55).abs() < 1e-6);
        assert_eq!(to_trigger(0.0), -32768);
        assert_eq!(to_trigger(1.0), 32767);
        assert_eq!(to_stick(-1.0), -32767);
        assert_eq!(axis_value(32767, 0, true), -1.0);
        assert_eq!(axis_value(-16384, -1, false), 16384.0 / 32767.0);
    }

    // ---- the force model on a simulated wheel and car

    struct Sim {
        x: f32,
        vx: f32,
        delta: f32, // game front wheel angle, degrees, left-positive
        yaw: f32,
        heading: f32,
    }

    /// The game's car, fitted to a logged drive: front wheel lock falls with speed (about 19 degrees
    /// at 60 km/h, 13 at 100 km/h) and so does the yaw for a given wheel angle (understeer; at
    /// 100 km/h about 2.4 times less than a car without tyre slip would turn).
    fn game_lock(speed: f32) -> f32 {
        55.0 / (1.0 + speed / 9.0)
    }

    thread_local! { static YAW_GAIN: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) }; }

    fn game_yaw(speed: f32, delta_deg: f32) -> f32 {
        YAW_GAIN.with(|g| g.get()) * speed * delta_deg.to_radians().tan() / 2.7 / (1.0 + (speed / 23.0).powi(2))
    }

    /// Spring, damper and friction as DirectInput describes them, on a rim with some inertia:
    /// full force accelerates it by 20 wheel-units/s² (8 Nm on a light rim at 900 degrees).
    fn wheel_force(out: &Output, x: f32, vx: f32) -> (f32, f32) {
        let k = out.spring_coeff as f32 / 10_000.0;
        let sat = out.spring_sat as f32 / 10_000.0;
        let c = out.centre as f32 / 10_000.0;
        let spring = SPRINGS as f32 * (-k * (x - c)).clamp(-sat, sat);
        let damper = -(out.damper as f32 / 10_000.0) * (vx / 2.0).clamp(-1.0, 1.0);
        let friction = out.friction as f32 / 10_000.0 + 0.02; // plus the base's own
        (spring + damper, friction)
    }

    /// Lets go of the wheel at `x0` at a steady `speed` (m/s) and returns the wheel position every
    /// 10 ms. The car's front wheels follow the wheel through the game's dead zone and lock.
    fn release(speed: f32, x0: f32, seconds: f32, cfg: &Config) -> Vec<f32> {
        let mut st = State::new();
        st.sign = 1.0;
        st.sign_locked = true;
        st.yaw_trusted = true;
        st.steer_native_ok = true;
        let lock = game_lock(speed);
        st.lock_deg = lock;
        let mut s = Sim { x: x0, vx: 0.0, delta: 0.0, yaw: 0.0, heading: 0.0 };
        let mut trace = Vec::new();
        let tick = 0.04f32;
        let mut now = 10_000u64;
        let mut out = Output::default();
        let mut shaper = Shaper::default();
        let steps_per_tick = 40;
        let total_ticks = ((seconds + 1.5) / tick) as usize;
        for n in 0..total_ticks {
            let held = (n as f32) * tick < 1.5; // the driver holds the wheel for 1.5 s first
            // The game: dead zone, lock, smoothing; the car: yaw follows the front wheels.
            let u = steer_curve(s.x, 1.0, cfg.steer_anti_deadzone);
            let g = ((u.abs() - 0.215) / 0.785).max(0.0).copysign(u);
            s.delta += (-g * lock - s.delta) * (1.0 - (-tick / 0.1).exp());
            let r = game_yaw(speed, s.delta);
            s.yaw += (r - s.yaw) * (1.0 - (-tick / 0.15).exp());
            s.heading += s.yaw * tick;
            let v_right = -1.3 * s.yaw + 0.03 * speed * speed * s.yaw / 10.0;
            let frame = Frame {
                in_vehicle: true,
                speed,
                v_right,
                v_fwd: speed,
                v_up: 0.0,
                vectors: true,
                in_air: false,
                steer_deg: s.delta,
                x: s.x,
                dt: tick,
                resumed: false,
                fade: 1.0,
                now,
                rumble_level: 0.0,
                rot: [0.0; 3],
                fwd: [0.0, 1.0, 0.0],
            };
            // The model's yaw rate is measured from the forward vector in tick(); here it is known.
            st.yaw_rate = s.yaw;
            let targets = st.forces(cfg, &frame).targets;
            now += 40;
            for step in 0..steps_per_tick {
                let h = 0.001;
                if step % 10 == 0 {
                    out = shaper.step(&targets, s.x, 0.01);
                }
                if held {
                    s.vx = 0.0;
                    continue;
                }
                let (f, mu) = wheel_force(&out, s.x, s.vx);
                if s.vx.abs() < 1e-3 && f.abs() <= mu {
                    s.vx = 0.0; // static friction holds it
                } else {
                    let fr = if s.vx.abs() >= 1e-3 { -mu * s.vx.signum() } else { -mu * f.signum() };
                    let before = s.vx;
                    s.vx += (f + fr) * 20.0 * h;
                    if before != 0.0 && before.signum() != s.vx.signum() && f.abs() <= mu {
                        s.vx = 0.0;
                    }
                }
                s.x = (s.x + s.vx * h).clamp(-1.0, 1.0);
            }
            if !held {
                trace.push(s.x);
            }
        }
        let _ = out;
        trace
    }

    #[test]
    fn released_wheel_returns_when_rolling() {
        let cfg = Config::default();
        for (kmh, x0) in [(10.0f32, 0.4f32), (15.0, -0.5), (25.0, 0.3), (40.0, 0.6), (50.0, -0.2), (60.0, -0.4), (90.0, 0.1), (90.0, -0.25), (130.0, 0.15)] {
            let trace = release(kmh / 3.6, x0, 4.0, &cfg);
            let peak = trace.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            let end = trace.last().copied().unwrap();
            // Oscillation: after the first second, how far it still swings.
            let late = trace[trace.len() / 2..].iter().fold(0.0f32, |m, v| m.max(v.abs()));
            println!("{kmh:>4} km/h from {x0:+.2}: peak {peak:.3}, after 2 s {late:.3}, end {end:+.3}");
            assert!(peak <= x0.abs() + 0.01, "{kmh} km/h: the wheel was pulled outwards");
            assert!(end.abs() < 0.08, "{kmh} km/h: the wheel did not come back ({end:+.3})");
            assert!(late < 0.12, "{kmh} km/h: the wheel keeps swinging ({late:.3})");
        }
    }

    /// Holds the wheel at `x` for 3 s at `speed` and returns the spring force there (+ = to the right).
    fn holding_force(speed: f32, x: f32, cfg: &Config) -> f32 {
        let mut st = State::new();
        st.sign = 1.0;
        st.sign_locked = true;
        st.yaw_trusted = true;
        st.steer_native_ok = true;
        let lock = game_lock(speed);
        st.lock_deg = lock;
        let (mut delta, mut yaw) = (0.0f32, 0.0f32);
        let mut out = Output::default();
        let mut shaper = Shaper::default();
        for n in 0..75 {
            let u = steer_curve(x, 1.0, cfg.steer_anti_deadzone);
            let g = ((u.abs() - 0.215) / 0.785).max(0.0).copysign(u);
            delta += (-g * lock - delta) * (1.0 - (-0.04f32 / 0.1).exp());
            let r = game_yaw(speed, delta);
            yaw += (r - yaw) * (1.0 - (-0.04f32 / 0.15).exp());
            st.yaw_rate = yaw;
            let frame = Frame {
                in_vehicle: true,
                speed,
                v_right: -1.3 * yaw + 0.03 * speed * speed * yaw / 10.0,
                v_fwd: speed,
                vectors: true,
                steer_deg: delta,
                x,
                dt: 0.04,
                fade: 1.0,
                now: 10_000 + n * 40,
                ..Frame::default()
            };
            let targets = st.forces(cfg, &frame).targets;
            for _ in 0..4 {
                out = shaper.step(&targets, x, 0.01);
            }
        }
        wheel_force(&out, x, 0.0).0
    }

    #[test]
    fn corners_build_weight() {
        let cfg = Config::default();
        let mut previous = 0.0f32;
        for x in [0.02f32, 0.05, 0.1, 0.2, 0.3] {
            let f30 = holding_force(30.0 / 3.6, x, &cfg);
            let f60 = holding_force(60.0 / 3.6, x, &cfg);
            let f100 = holding_force(100.0 / 3.6, x, &cfg);
            println!("wheel {x:+.2}: force at 30 km/h {f30:+.3}, 60 km/h {f60:+.3}, 100 km/h {f100:+.3}");
            assert!(f30 < 0.0 && f60 < 0.0 && f100 < 0.0, "the wheel must be pulled back towards straight");
            assert!(f60.abs() >= previous - 1e-3, "more lock must not get lighter before the grip limit");
            previous = f60.abs();
        }
        let mut no_corner = cfg;
        no_corner.cornering = 0.0;
        let with = holding_force(60.0 / 3.6, 0.1, &cfg).abs();
        let without = holding_force(60.0 / 3.6, 0.1, &no_corner).abs();
        println!("60 km/h, wheel 0.10: {with:.3} with cornering load, {without:.3} without");
        assert!(with > without * 1.3, "cornering load should add clear weight");
    }

    #[test]
    fn released_wheel_settles_in_a_twitchy_car() {
        // A car that turns 60 % more for the same wheel angle than the one in the logged drive.
        YAW_GAIN.with(|g| g.set(1.6));
        let cfg = Config::default();
        for (kmh, x0) in [(30.0f32, 0.4f32), (60.0, -0.3), (100.0, 0.15), (130.0, -0.12), (160.0, 0.1)] {
            let trace = release(kmh / 3.6, x0, 5.0, &cfg);
            let peak = trace.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            let late = trace[trace.len() * 3 / 5..].iter().fold(0.0f32, |m, v| m.max(v.abs()));
            println!("twitchy {kmh:>4} km/h from {x0:+.2}: peak {peak:.3}, last 2 s {late:.3}");
            if std::env::var_os("STUUR_TRACE").is_some() {
                let s: Vec<String> = trace.iter().step_by(10).map(|v| format!("{v:+.3}")).collect();
                println!("    {}", s.join(" "));
            }
            assert!(peak <= x0.abs() + 0.02, "{kmh} km/h: pulled outwards");
            // It may come to rest a little off-centre (friction holds it), but must not swing.
            assert!(late < 0.08, "{kmh} km/h: did not settle ({late:.3})");
        }
        YAW_GAIN.with(|g| g.set(1.0));
    }

    #[test]
    fn released_wheel_stays_put_at_standstill() {
        let cfg = Config::default();
        let trace = release(0.0, 0.4, 3.0, &cfg);
        let peak = trace.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        println!("standstill from +0.40: peak {peak:.3}, end {:+.3}", trace.last().unwrap());
        assert!(peak <= 0.41);
    }

    // ---- live test with the real wheel: `cargo test -- --ignored`

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(name: *const u16) -> Handle;
    }

    thread_local! { static CALL: RefCell<u64> = const { RefCell::new(0) }; }
    static mut RESULT: [u64; 16] = [0; 16];
    static SIM_START: OnceLock<Instant> = OnceLock::new();

    unsafe extern "C" fn fake_register(_: Handle, _: extern "C" fn()) {}
    unsafe extern "C" fn fake_wait(_: u32) {}
    unsafe extern "C" fn fake_init(hash: u64) {
        CALL.with(|c| *c.borrow_mut() = hash);
    }
    unsafe extern "C" fn fake_push(_: u64) {}
    unsafe extern "C" fn fake_call() -> *mut u64 {
        let hash = CALL.with(|c| *c.borrow());
        let t = SIM_START.get_or_init(Instant::now).elapsed().as_secs_f32();
        let f = |v: f32| v.to_bits() as u64;
        // A gentle left turn at 72 km/h, in the packed layout the game uses.
        let heading = 0.25 * t;
        let speed = 20.0f32;
        let mut r = [0u64; 16];
        match hash {
            PLAYER_PED_ID => {
                r[0] = 0x1111;
                r[1] = 0x2222;
            }
            GET_VEHICLE_PED_IS_USING => {
                r[0] = 0x3333;
                r[1] = 0x4444;
            }
            GET_ENTITY_SPEED => r[0] = f(speed),
            GET_ENTITY_FORWARD_VECTOR => r[0] = f(-heading.sin()) | (f(heading.cos()) << 32),
            GET_ENTITY_SPEED_VECTOR => r[0] = f(-0.3) | (f(speed) << 32),
            _ => {}
        }
        let p = std::ptr::addr_of_mut!(RESULT);
        *p = r;
        p as *mut u64
    }

    /// A wheel and separate pedals made as SDL virtual joysticks, mapped like the wizard does, read
    /// through the plugin's virtual pad. Needs no hardware: `cargo test -- --ignored virtual_wheel`.
    #[test]
    #[ignore]
    fn virtual_wheel_and_pedals() {
        unsafe {
            let sdl_path = std::env::var("STUUR_SDL").expect("STUUR_SDL = path of SDL3.dll");
            let dir = std::env::var("STUUR_FFB_DIR").expect("STUUR_FFB_DIR = an empty test folder");
            let h = LoadLibraryW(wide(&sdl_path).as_ptr());
            assert!(!h.is_null(), "SDL3.dll did not load");
            let set_main_ready: unsafe extern "C" fn() = sym(h, "SDL_SetMainReady").unwrap();
            let init: unsafe extern "C" fn(u32) -> bool = sym(h, "SDL_Init").unwrap();
            let update_gamepads: unsafe extern "C" fn() = sym(h, "SDL_UpdateGamepads").unwrap();
            let get_gamepads: unsafe extern "C" fn(*mut i32) -> *mut u32 = sym(h, "SDL_GetGamepads").unwrap();
            let open_gamepad: unsafe extern "C" fn(u32) -> Handle = sym(h, "SDL_OpenGamepad").unwrap();
            let gamepad_name: unsafe extern "C" fn(Handle) -> *const c_char = sym(h, "SDL_GetGamepadName").unwrap();
            let gamepad_axis: unsafe extern "C" fn(Handle, i32) -> i16 = sym(h, "SDL_GetGamepadAxis").unwrap();
            let gamepad_button: unsafe extern "C" fn(Handle, i32) -> bool = sym(h, "SDL_GetGamepadButton").unwrap();
            set_main_ready();
            assert!(init(0x200 | 0x2000), "SDL_Init failed");
            let sdl = load_sdl().expect("SDL functions");
            let _ = SDL.set(sdl);

            // A "wheel" and "pedals", neither of them a gamepad, like real ones.
            let make = |name: &'static CStr, product: u16, axes: u16, buttons: u16| {
                let desc = VirtualDesc {
                    version: std::mem::size_of::<VirtualDesc>() as u32,
                    kind: if buttons > 0 { 2 } else { 9 }, // wheel, throttle
                    padding: 0,
                    vendor_id: 0x1234,
                    product_id: product,
                    naxes: axes,
                    nbuttons: buttons,
                    nballs: 0,
                    nhats: 0,
                    ntouchpads: 0,
                    nsensors: 0,
                    padding2: [0; 2],
                    button_mask: 0,
                    axis_mask: 0,
                    name: name.as_ptr(),
                    touchpads: std::ptr::null(),
                    sensors: std::ptr::null(),
                    userdata: std::ptr::null_mut(),
                    update: None,
                    set_player_index: std::ptr::null(),
                    rumble: None,
                    rumble_triggers: std::ptr::null(),
                    set_led: std::ptr::null(),
                    send_effect: std::ptr::null(),
                    set_sensors_enabled: std::ptr::null(),
                    cleanup: std::ptr::null(),
                };
                let id = (sdl.attach_virtual_joystick)(&desc);
                assert!(id != 0, "attach {name:?}: {}", sdl_error(&sdl));
                (id, (sdl.open_joystick)(id))
            };
            let (wheel_id, wheel) = make(c"Test Wheel", 1, 2, 4);
            let (pedal_id, pedals) = make(c"Test Pedals", 2, 3, 0);
            assert!(!(sdl.is_gamepad)(wheel_id) && !(sdl.is_gamepad)(pedal_id));
            let wg = guid_hex(&(sdl.get_joystick_guid_for_id)(wheel_id));
            let pg = guid_hex(&(sdl.get_joystick_guid_for_id)(pedal_id));
            fs::write(
                PathBuf::from(&dir).join("mapping.txt"),
                format!("{wg},Stuur Test Wheel,leftx:a0,a:b0,\r\n{pg},Pedals Test Pedals,righttrigger:a0~,lefttrigger:a1~,\r\n"),
            )
            .unwrap();
            // Wheel a bit to the right with button 0 down; gas fully pressed, brake released.
            (sdl.set_joystick_virtual_axis)(wheel, 0, 16000);
            (sdl.set_joystick_virtual_button)(wheel, 0, true);
            (sdl.set_joystick_virtual_axis)(pedals, 0, -32768);
            (sdl.set_joystick_virtual_axis)(pedals, 1, 32767);

            let mut manager = Manager::new();
            let mut vpad: Handle = std::ptr::null_mut();
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(4) {
                manager.step();
                for _ in 0..10 {
                    update_gamepads();
                    let mut n = 0i32;
                    let ids = get_gamepads(&mut n);
                    for i in 0..n.max(0) as usize {
                        let g = open_gamepad(*ids.add(i));
                        if CStr::from_ptr(gamepad_name(g)).to_bytes() == b"Stuur (FFB)" {
                            vpad = g;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
            assert!(!vpad.is_null(), "virtual pad not found");
            update_gamepads();
            let (lx, lt, rt, a) = (gamepad_axis(vpad, 0), gamepad_axis(vpad, 4), gamepad_axis(vpad, 5), gamepad_button(vpad, 0));
            let expect = to_stick(steer_curve(16000.0 / 32767.0, 1.0, load_f32(&STEER_ADZ)));
            println!("virtual pad: LEFTX {lx} (expected {expect}), LT {lt}, RT {rt}, A {a}");
            assert_eq!(lx, expect, "steering from the wheel device");
            assert!(rt > 32000, "gas from the pedal device");
            assert!(lt < 300, "brake released on the pedal device");
            assert!(a, "button A from the wheel device");
            // Unplug the pedals: the gas must drop to released, not stay pressed.
            (sdl.detach_virtual_joystick)(pedal_id);
            for _ in 0..3 {
                manager.step();
                update_gamepads();
                std::thread::sleep(Duration::from_millis(50));
            }
            update_gamepads();
            let rt = gamepad_axis(vpad, 5);
            println!("after unplugging the pedals: RT {rt}");
            assert!(rt < 300, "gas must be released when the pedals are gone");
        }
    }

    #[test]
    #[ignore]
    fn live_wheel() {
        unsafe {
            let sdl_path = std::env::var("STUUR_SDL").expect("STUUR_SDL = path of SDL3.dll");
            assert!(std::env::var_os("STUUR_FFB_DIR").is_some(), "STUUR_FFB_DIR = folder with mapping.txt and ffb.ini");
            assert!(std::env::var_os("SDL_GAMECONTROLLERCONFIG").is_none(), "unset SDL_GAMECONTROLLERCONFIG for this test");
            let h = LoadLibraryW(wide(&sdl_path).as_ptr());
            assert!(!h.is_null(), "SDL3.dll did not load");
            let set_main_ready: unsafe extern "C" fn() = sym(h, "SDL_SetMainReady").unwrap();
            let init: unsafe extern "C" fn(u32) -> bool = sym(h, "SDL_Init").unwrap();
            let set_hint: unsafe extern "C" fn(*const c_char, *const c_char) -> bool = sym(h, "SDL_SetHint").unwrap();
            let update_gamepads: unsafe extern "C" fn() = sym(h, "SDL_UpdateGamepads").unwrap();
            let get_gamepads: unsafe extern "C" fn(*mut i32) -> *mut u32 = sym(h, "SDL_GetGamepads").unwrap();
            let open_gamepad: unsafe extern "C" fn(u32) -> Handle = sym(h, "SDL_OpenGamepad").unwrap();
            let gamepad_name: unsafe extern "C" fn(Handle) -> *const c_char = sym(h, "SDL_GetGamepadName").unwrap();
            let gamepad_axis: unsafe extern "C" fn(Handle, i32) -> i16 = sym(h, "SDL_GetGamepadAxis").unwrap();
            let rumble_gamepad: unsafe extern "C" fn(Handle, u16, u16, u32) -> bool = sym(h, "SDL_RumbleGamepad").unwrap();
            set_main_ready();
            set_hint(c"SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS".as_ptr(), c"1".as_ptr());
            assert!(init(0x200 | 0x2000), "SDL_Init failed");

            // VODKA's side: poll SDL all the time and open every gamepad that shows up.
            let mut manager = Manager::new();
            let mut opened: Vec<(u32, Handle, String)> = Vec::new();
            let pump = |opened: &mut Vec<(u32, Handle, String)>| {
                update_gamepads();
                let mut n = 0i32;
                let ids = get_gamepads(&mut n);
                for i in 0..n.max(0) as usize {
                    let id = *ids.add(i);
                    if !opened.iter().any(|o| o.0 == id) {
                        let g = open_gamepad(id);
                        let name = CStr::from_ptr(gamepad_name(g)).to_string_lossy().into_owned();
                        opened.push((id, g, name));
                    }
                }
            };
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(4) {
                manager.step();
                for _ in 0..10 {
                    pump(&mut opened);
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
            let names: Vec<&str> = opened.iter().map(|o| o.2.as_str()).collect();
            println!("gamepads seen by the 'game': {names:?}");
            let vpad = opened.iter().find(|o| o.2 == "Stuur (FFB)").expect("virtual pad not found").1;
            assert!(!names.iter().any(|n| n.contains("FANATEC")), "the wheel must not be a gamepad itself");
            println!(
                "virtual pad now: LEFTX={} LT={} RT={} (wheel raw x={:+.3})",
                gamepad_axis(vpad, 0),
                gamepad_axis(vpad, 4),
                gamepad_axis(vpad, 5),
                read_source(SDL.get().unwrap(), 0, device_joy(0), Source::Axis { index: 0, half: 0, invert: false })
                    .unwrap_or(f32::NAN)
            );
            assert!(rumble_gamepad(vpad, 1000, 30000, 300), "rumble refused");
            println!("rumble arrived: {}", RUMBLE.load(Ordering::Relaxed));
            assert_eq!(RUMBLE.load(Ordering::Relaxed), 30000);
            assert!(FFB_OPENED_MS.load(Ordering::Relaxed) != 0, "force feedback was not set up; see ffb.log");

            // Force feedback ticks with scripted telemetry, with the 'game' polling meanwhile.
            let vice = Vice {
                script_register: fake_register,
                script_wait: fake_wait,
                native_init: fake_init,
                native_push: fake_push,
                native_call: fake_call,
            };
            let mut state = State::new();
            SIM_START.get_or_init(Instant::now);
            let t0 = Instant::now();
            let (mut ticks, mut worst) = (0u32, Duration::ZERO);
            while t0.elapsed() < Duration::from_secs(5) {
                pump(&mut opened);
                let before = Instant::now();
                state.tick(&vice);
                worst = worst.max(before.elapsed());
                ticks += 1;
                std::thread::sleep(Duration::from_millis(30));
            }
            println!("ticks: {ticks}, slowest tick: {worst:?}, layout {:?}, fmax {:.3}", state.layout, state.fmax);
            if let Ok(mut guard) = WHEEL.lock() {
                if let Some(wheel) = guard.as_mut() {
                    println!("effects: restarts {}, status works {}, sent {:?}", wheel.restarts, wheel.status_works, wheel.sent);
                    // A gentle 8 % knock, to see the wheel accept the one-shot effect.
                    let hr = wheel.knock(800);
                    println!("knock: 0x{:08x}", hr as u32);
                    assert!(hr >= 0, "knock refused");
                    std::thread::sleep(Duration::from_millis(200));
                    let _sdl_lock = SdlLock::new(SDL.get().unwrap());
                    wheel.apply(Output::default());
                }
            }
            assert_eq!(state.layout, V3Layout::Packed);
        }
    }
}
