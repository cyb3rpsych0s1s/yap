use super::ftlog::{Native, REF_INSTR_SIZE, is_string_ref, message};
use crate::config;
use crate::log::{chan, ftlog, red4};
use std::sync::OnceLock;

use red4ext_rs::{
    SdkEnv, VoidPtr, addr_hashes,
    types::{
        CALL_INSTR_SIZE, CName, Function, IScriptable, InvokeStatic, OPCODE_SIZE, RedString,
        ScriptRef, StackFrame,
    },
};

#[derive(Clone, Copy)]
enum Level {
    Info,
    Warn,
    Error,
}

/// a global `LogChannel*(channel: CName, text: script_ref<String>)` native,
/// which reads its arguments but logs nothing in retail builds
struct Channel {
    name: &'static str,
    level: Level,
}

/// with their address hashes in RED4ext's address database, any of which resolves to the native
static NATIVES: [(Channel, &[u32]); 3] = [
    (
        Channel {
            name: "LogChannel",
            level: Level::Info,
        },
        &[0xB7C91CD0], // 0x140D279D8 (2.31)
    ),
    (
        Channel {
            name: "LogChannelWarning",
            level: Level::Warn,
        },
        &[0xA9621FA6], // 0x14205573C (2.31)
    ),
    (
        Channel {
            name: "LogChannelError",
            level: Level::Error,
        },
        &[0x63201EDA], // 0x140D279D8 (2.31)
    ),
];

/// natives sharing one address (identical code folding: `LogChannel` and `LogChannelError` in 2.31,
/// all three in 2.51) can only be hooked once: one detour per address, told apart by the callee's name
struct Slot {
    target: Native,
    natives: Vec<&'static Channel>,
}

static SLOTS: [OnceLock<Slot>; 3] = [OnceLock::new(), OnceLock::new(), OnceLock::new()];

/// the same tag for all three natives, which the level already tells apart
const TAG: &str = "LogChannel";

/// `[LogChannel:<channel>] Class::Func msg`
fn log(native: &Channel, channel: CName, caller: Option<&Function>, msg: &RedString) {
    let channel = channel.as_str();
    let Some(msg) = message(msg) else {
        return red4::trace!("{}:{channel}: dropped empty or invalid text", native.name);
    };
    let (grey, cyan, reset) = (ftlog::color(), chan::color(), chan::reset());
    let caller = crate::config::caller(caller);
    match native.level {
        Level::Info => chan::pipe!("[{grey}{TAG}{reset}:{cyan}{channel}{reset}] {caller}{msg}"),
        Level::Warn => chan::warn!("[{grey}{TAG}{reset}:{cyan}{channel}{reset}] {caller}{msg}"),
        Level::Error => chan::error!("[{grey}{TAG}{reset}:{cyan}{channel}{reset}] {caller}{msg}"),
    }
}

/// logs the call's `(channel, text)` arguments, then leaves them for the original native
unsafe fn capture(f: *mut StackFrame, natives: &[&'static Channel]) {
    unsafe {
        let frame = &mut *f;
        if !frame.has_code() {
            return;
        }
        let named = |func: &Function| {
            natives
                .iter()
                .copied()
                .find(|native| func.short_name() == CName::new(native.name))
        };
        let callee = frame
            .instr_at::<InvokeStatic>(-CALL_INSTR_SIZE - OPCODE_SIZE)
            .and_then(|call| { call.func }.as_ref());
        // script caller, as a pointer so that its borrow of the frame ends before stepping
        let from_script = callee.is_some();
        let (native, caller) = match callee {
            Some(callee) => match named(callee) {
                Some(native) => (native, config::func(frame).map(std::ptr::from_ref)),
                None => return, // another native sharing the address
            },
            // not called from scripts (e.g. from another native plugin, like Codeware's `Red::Log`):
            // `Function::Execute` leaves the frame's function null, so `LogChannel` and `LogChannelError`
            // can't be told apart there, Codeware only calls `LogChannel`
            None => (
                config::func(frame).and_then(named).unwrap_or(natives[0]),
                None,
            ),
        };

        let state = frame.args_state();
        let channel = StackFrame::get_arg::<CName>(frame);
        let msg = if from_script {
            // evaluate the expression by value, rather than referencing a temporary
            // which the engine destroys as soon as the argument has been read
            if is_string_ref(f) {
                for _ in 0..REF_INSTR_SIZE {
                    frame.step();
                }
            }
            Some(StackFrame::get_arg::<RedString>(frame))
        } else {
            // the natives always read `text` as a ref (both out-pointers set),
            // so native callers must pass a `script_ref<String>`
            StackFrame::get_arg::<ScriptRef<RedString>>(frame)
                .value()
                .cloned()
        };
        frame.restore_args(state);

        match msg {
            Some(msg) => log(native, channel, caller.and_then(|c| c.as_ref()), &msg),
            None => red4::trace!("{}:{channel}: no text from native caller", native.name),
        }
    }
}

/// one detour per hook slot, each capturing for the natives of its own slot
macro_rules! detours {
    ($($detour:ident => $slot:literal),* $(,)?) => {$(
        unsafe extern "C" fn $detour(
            i: *mut IScriptable,
            f: *mut StackFrame,
            a3: VoidPtr,
            a4: VoidPtr,
            cb: Native,
        ) {
            unsafe {
                if let Some(slot) = SLOTS[$slot].get() {
                    capture(f, &slot.natives);
                }
                super::cet::forwarding(|| cb(i, f, a3, a4))
            }
        }
    )*};
}

detours! { detour_0 => 0, detour_1 => 1, detour_2 => 2 }

::red4ext_rs::hooks! {
    static HOOK_0: fn(i: *mut IScriptable, f: *mut StackFrame, a3: VoidPtr, a4: VoidPtr) -> ();
    static HOOK_1: fn(i: *mut IScriptable, f: *mut StackFrame, a3: VoidPtr, a4: VoidPtr) -> ();
    static HOOK_2: fn(i: *mut IScriptable, f: *mut StackFrame, a3: VoidPtr, a4: VoidPtr) -> ();
}

type Hook = *mut ::red4ext_rs::Hook<
    unsafe extern "C" fn(*mut IScriptable, *mut StackFrame, VoidPtr, VoidPtr),
    unsafe extern "C" fn(*mut IScriptable, *mut StackFrame, VoidPtr, VoidPtr, Native),
>;
type Detour = unsafe extern "C" fn(*mut IScriptable, *mut StackFrame, VoidPtr, VoidPtr, Native);

/// `None` when every hash is missing from the address database, e.g. after a game patch
fn target(hashes: &[u32]) -> Option<usize> {
    hashes
        .iter()
        .map(|&hash| addr_hashes::resolve(hash))
        .find(|&addr| addr != 0)
}

/// e.g. `LogChannel/LogChannelError`
fn names(natives: &[&Channel]) -> String {
    natives
        .iter()
        .map(|native| native.name)
        .collect::<Vec<_>>()
        .join("/")
}

/// the natives grouped by the address they resolve to, in declaration order
fn groups() -> Vec<(usize, Vec<&'static Channel>)> {
    let mut groups: Vec<(usize, Vec<&'static Channel>)> = vec![];
    for (native, hashes) in &NATIVES {
        let Some(addr) = target(hashes) else {
            red4::warn!(
                "unable to resolve {} ({hashes:#X?}), not hooked",
                native.name
            );
            continue;
        };
        match groups.iter_mut().find(|(a, _)| *a == addr) {
            Some((_, natives)) => natives.push(native),
            None => groups.push((addr, vec![native])),
        }
    }
    groups
}

pub fn attach_hook(env: &SdkEnv) {
    let hooks: [(Hook, Detour); 3] = unsafe {
        [
            (HOOK_0, detour_0 as Detour),
            (HOOK_1, detour_1),
            (HOOK_2, detour_2),
        ]
    };
    for (((addr, natives), (hook, detour)), slot) in groups().into_iter().zip(hooks).zip(&SLOTS) {
        let target = unsafe { std::mem::transmute::<usize, Native>(addr) };
        let names = names(&natives);
        // set before attaching: the detour may run as soon as the hook is in place
        if slot.set(Slot { target, natives }).is_err() {
            red4::warn!("{names} already hooked");
            continue;
        }
        unsafe { env.attach_hook(hook, target, detour) };
        red4::info!("attached native internal hook for {names}");
    }
}

pub fn detach_hook(env: &SdkEnv) {
    for slot in SLOTS.iter().rev().filter_map(OnceLock::get) {
        unsafe { env.detach_hook(slot.target) };
        red4::info!("detached native internal hook for {}", names(&slot.natives));
    }
}
