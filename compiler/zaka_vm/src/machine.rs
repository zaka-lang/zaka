use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::Write;

use bon::Builder;
use strum::Display;
use strum::EnumIter;
use strum::EnumString;
use zakac_borrow_checker::options::OverflowMode;
use zakac_codegen_target_vm::bc::FmtArg;
use zakac_codegen_target_vm::bc::Module;
use zakac_codegen_target_vm::bc::Op;
use zakac_codegen_target_vm::bc::SliceSource;
use zakac_codegen_target_vm::bc::Slot;
use zakac_codegen_target_vm::bc::TrapCode;
use zakac_i18n::t;
use zakac_ir_builder::ir::CmpOp;
use zakac_ir_builder::ir::HaltCause;
use zakac_ir_builder::ir::InfixOp;
use zakac_ir_builder::ir::PrefixOp;
use zakac_ir_builder::ir::RingsAct;
use zakac_ir_builder::ir::shown_name;
use zakac_ir_builder::switch::unsigned_bits;
use zakac_ir_builder::value::EvalError;
use zakac_ir_builder::value::Value;
use zakac_ir_builder::value::compare;
use zakac_ir_builder::value::convert;
use zakac_ir_builder::value::infix;
use zakac_ir_builder::value::infix_wrapping;
use zakac_ir_builder::value::prefix;
use zakac_ir_builder::value::prefix_wrapping;
use zakac_rust_sugars::do_for;
use zakac_rust_sugars::do_if;
use zakac_rust_sugars::do_while;
use zakac_rust_sugars::ret_if;
use zakac_rust_sugars::tern;
use zakac_semcheck::kind::DataKind;
use zakac_semcheck::kind::IntKind;
use zakac_semcheck::kind::Width;

mod ffi;
mod host;

use zaka_host::Gate;
use zaka_host::Grant;
use zaka_host::MemWorld;
use zaka_host::Right;
use zaka_host::World;

use crate::mem::Mem;
use crate::mem::Origin;
use crate::print::HELD_FIELD;
use crate::print::list_text;
use crate::print::shown_text;
use crate::print::slice_parts;
use crate::print::text;
use crate::print::text_at;
use crate::statics::Placed;
use crate::statics::seq_octets;
use crate::trap::Trap;
use crate::trap::TrapFrame;
use crate::trap::TrapKind;
use crate::trap::hex;

mod collector;
mod deep;
mod pipes;
mod threads;

pub use threads::ThreadState;
pub use threads::TrapMode;
mod table;

/// The kind of a pointer difference.
const ISIZE: IntKind = IntKind::new(true, Width::Platform);

/// How the variables of a run sit in the address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, EnumIter, Display, EnumString)]
#[strum(serialize_all = "lowercase")]
pub enum FrameMode
{
    /// Each variable in a block of its own with a red zone after it, so a
    /// read or write past a variable traps.
    #[default]
    Checked,
    /// The locals of a call next to each other in one block at C offsets,
    /// and the globals next to each other in one more, so a read or write past
    /// a variable reaches the next one, as in C.
    Packed,
}

/// Settings and limits for a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Builder)]
pub struct RunOptions
{
    /// The most nested calls, the main function included.
    #[builder(default = 4096)]
    pub max_depth: u32,
    /// The most ops to run, or `None` for no limit.
    pub max_steps: Option<u64>,
    /// The most live heap octets; an allocation past it fails.
    #[builder(default = 256 << 20)]
    pub max_heap: u64,
    /// The most octets of the stack region; a call with no room for its
    /// locals traps.
    #[builder(default = 1 << 20)]
    pub max_stack: u64,
    /// How the variables sit in the address space.
    #[builder(default)]
    pub frames: FrameMode,
    /// Whether the command line lists the heap blocks left unfreed when
    /// the run ends; the machine itself keeps no list.
    #[builder(default)]
    pub leaks: bool,
    /// What a thread does when it traps.
    #[builder(default)]
    pub trap: TrapMode,
    /// Clock reads and random bits return zero during a comptime run so a
    /// build is repeatable.
    #[builder(default)]
    pub fixed_clock: bool,
    /// The seed that shuffles the turns of the threads: each turn takes a count
    /// of ops and goes to a thread that can run, both drawn from it. `None`
    /// keeps the fixed turns, the same on each run.
    pub shuffle: Option<u64>,
}

impl Default for RunOptions
{
    fn default() -> Self { RunOptions::builder().build() }
}

/// What the host hands the start block of a program.
#[derive(Debug, Clone, PartialEq, Eq, Default, Builder)]
pub struct HostData
{
    /// The arguments of the run, the name of the program first, as in C.
    #[builder(default)]
    pub args: Vec<String>,
    /// The environment variables, one `NAME=VALUE` text for each.
    #[builder(default)]
    pub env: Vec<String>,
}

impl HostData
{
    /// A run with no arguments past the name of the program and no
    /// environment, as the browser gives.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the program.
    ///
    /// # Returns
    ///
    /// The host data.
    pub fn program(name: &str) -> Self
    {
        HostData::builder().args(vec![name.to_string()]).build()
    }
}

/// Run a module with the default limits, writing its output to `out`.
///
/// # Arguments
///
/// * `module` - The module.
/// * `out` - Where print ops write.
///
/// # Returns
///
/// `Ok` when the main function returns, or the trap that stopped it.
pub fn run(module: &Module, out: &mut dyn Write) -> Result<(), Box<Trap>>
{
    run_with(module, out, &RunOptions::default())
}

/// Run a module, writing its output to `out` as it goes.
///
/// # Arguments
///
/// * `module` - The module.
/// * `out` - Where print ops write.
/// * `options` - The limits.
///
/// # Returns
///
/// `Ok` when the main function returns, or the trap that stopped it.
pub fn run_with(
    module: &Module, out: &mut dyn Write, options: &RunOptions,
) -> Result<(), Box<Trap>>
{
    run_and_keep(module, out, options, &HostData::default()).1
}

/// Run a module like [`run_with`], and keep the machine, so the caller can
/// look at what the run left behind, such as the heap blocks never freed.
///
/// # Arguments
///
/// * `module` - The module.
/// * `out` - Where print ops write.
/// * `options` - The limits.
/// * `host` - The arguments and the environment for the start block.
///
/// # Returns
///
/// The machine where the run stopped, and `Ok` when the main function
/// returned or the trap that stopped it, boxed: a trap is made once, when a run
/// stops.
pub fn run_and_keep(
    module: &Module, out: &mut dyn Write, options: &RunOptions, host: &HostData,
) -> (Machine, Result<(), Box<Trap>>)
{
    // A run in storage touches no file or variable of the host, so it holds
    // each right.
    let gate = Gate::new(zaka_host::Grants::all());
    run_in(
        module,
        out,
        options,
        host,
        (Box::new(MemWorld::default()), gate),
        &mut |_, _| {},
    )
}

/// Run a module like [`run_and_keep`], with the host functions reaching a
/// world of the caller's, such as the terminal.
///
/// # Arguments
///
/// * `module` - The module.
/// * `out` - Where print ops write.
/// * `options` - The limits.
/// * `host` - The arguments and the environment for the start block.
/// * `reach` - The world, and the gate of its rights.
/// * `stopped` - Told of each thread that stops at a trap while the program
///   goes on, as it stops, with its number.
///
/// # Returns
///
/// The machine where the run stopped, and `Ok` when the main function
/// returned or the trap that stopped it.
pub fn run_in(
    module: &Module, out: &mut dyn Write, options: &RunOptions, host: &HostData,
    reach: (Box<dyn World>, Gate), stopped: &mut dyn FnMut(usize, &Trap),
) -> (Machine, Result<(), Box<Trap>>)
{
    let (world, gate) = reach;
    let mut machine = Machine::new(module.clone(), *options);
    machine.set_gate(gate);
    machine.set_host(host);
    machine.set_world(world);
    let result = drive(&mut machine, out, stopped);
    (machine, result)
}

/// Run a machine to its end, writing its output as it goes.
///
/// # Arguments
///
/// * `machine` - The machine.
/// * `out` - Where print ops write.
/// * `stopped` - Told of each thread that stops at a trap from here on, as it
///   stops, after the output so far is flushed.
///
/// # Returns
///
/// `Ok` when the main function returns, or the trap that stopped it.
pub fn drive(
    machine: &mut Machine, out: &mut dyn Write, stopped: &mut dyn FnMut(usize, &Trap),
) -> Result<(), Box<Trap>>
{
    let mut told = machine.thread_stop_count();
    while machine.running()
    {
        machine.step();
        drain(machine, out)?;
        do_if!(
            machine.thread_stop_count() != told,
            told = tell_stops(machine, out, told, stopped)
        );
    }
    machine.state().trap().cloned().map_or(Ok(()), |t| Err(Box::new(t)))
}

/// Flush the output so far, then tell of each thread stop past the ones told,
/// as native code writes its line once the output before it is out.
///
/// # Arguments
///
/// * `machine` - The machine.
/// * `out` - Where print ops write.
/// * `told` - The count of stops told before.
/// * `stopped` - Told of each new stop.
///
/// # Returns
///
/// The count of stops told now.
fn tell_stops(
    machine: &Machine, out: &mut dyn Write, told: usize,
    stopped: &mut dyn FnMut(usize, &Trap),
) -> usize
{
    let _ = out.flush();
    machine.thread_stops(told).for_each(|(n, t)| stopped(n, t));
    machine.thread_stop_count()
}

/// Write what the machine printed since the last call, and clear it.
///
/// # Arguments
///
/// * `machine` - The machine.
/// * `out` - Where the text goes.
///
/// # Returns
///
/// `Ok`, or a trap at the op that printed when the write fails.
fn drain(machine: &mut Machine, out: &mut dyn Write) -> Result<(), Box<Trap>>
{
    // shortcut: standard error goes to the process's own; give the run a
    // writer for it when a caller needs to catch it.
    do_if!(!machine.err.is_empty(), {
        let _ = std::io::stderr().write_all(machine.err.as_bytes());
        machine.err.clear();
    });
    ret_if!(machine.out.is_empty(), Ok(()));
    let written = out.write_all(machine.out.as_bytes());
    machine.out.clear();
    written.map_err(|e| Box::new(machine.trap(TrapKind::Write { msg: e.to_string() })))
}

/// A call in progress.
#[derive(Debug, Clone, PartialEq, Eq, Builder)]
pub struct Frame
{
    /// The function index.
    pub func: u32,
    /// The index of the next op.
    pub pc: u32,
    /// The depth of the operand stack when the call began, after its
    /// arguments were taken; the values over it belong to the call.
    pub depth: usize,
    /// The address of each local of the call, parameters first.
    #[builder(default)]
    pub locals: Vec<u64>,
    /// The blocks the call took in the stack region, freed when it
    /// returns: one per local, or one for all of them when packed.
    #[builder(default)]
    pub blocks: Vec<u64>,
    /// The top of the stack region before the call took its blocks.
    #[builder(default)]
    pub sp: u64,
}

/// The variables a stack or static block holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Builder)]
pub struct Owner
{
    /// The function of a local or a frame; `None` for globals.
    pub func: Option<u32>,
    /// The slot index in the locals of the function, or in the globals;
    /// `None` for a block that holds them all.
    pub slot: Option<u32>,
}

/// What a stack or static block holds, named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held<'m>
{
    /// One local of a call.
    Local
    {
        /// The name of the local.
        name: &'m str,
        /// The name of the function.
        func: &'m str,
    },
    /// One global.
    Global
    {
        /// The name of the global.
        name: &'m str,
    },
    /// Each local of a call, packed.
    Frame
    {
        /// The name of the function.
        func: &'m str,
    },
    /// Each global, packed.
    Globals,
    /// A static text, with its index in the module.
    Text(u32),
    /// A static list, with its index in the module.
    Seq(u32),
}

/// A variable of a packed block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Builder)]
pub struct PackedVar<'m>
{
    /// Its offset from the start of the block.
    pub offset: u64,
    /// Its octet count.
    pub len: u64,
    /// Its name.
    pub name: &'m str,
    /// Its kind.
    pub kind: DataKind,
}

/// A slot as a variable of a packed block.
///
/// # Arguments
///
/// * `s` - The slot.
/// * `offset` - Its offset in the block.
/// * `platform` - The platform bits.
///
/// # Returns
///
/// The variable.
fn packed_var(s: &Slot, offset: u64, platform: u16) -> PackedVar<'_>
{
    let len = u64::from(s.kind.size(platform));
    PackedVar::builder()
        .offset(offset)
        .len(len)
        .name(s.name.as_str())
        .kind(s.kind)
        .build()
}

/// Where each slot sits in a packed block, set out as C sets out the
/// fields of a struct, and the octet count of the block.
///
/// # Arguments
///
/// * `slots` - The slots.
/// * `platform` - The platform bits.
///
/// # Returns
///
/// The offset of each slot, and the size.
fn packed(slots: &[Slot], platform: u16) -> (Vec<u64>, u64)
{
    let mut end = 0u64;
    let mut place = |s: &Slot| {
        let at = end.next_multiple_of(u64::from(s.kind.align(platform).max(1)));
        end = at + u64::from(s.kind.size(platform));
        at
    };
    let offsets = slots.iter().map(&mut place).collect();
    (offsets, end)
}

/// Where a run stands. A trap is final: further steps change nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State
{
    /// Ops remain to run.
    Running,
    /// The main function returned.
    Finished,
    /// The program stopped before its end.
    Trapped(Trap),
    /// The program waits for a line of standard input: the world has none
    /// so far. [`Machine::give_input`] or [`Machine::close_input`] goes on.
    Waiting,
}

impl State
{
    /// The trap, when the run stopped before its end.
    ///
    /// # Returns
    ///
    /// The trap, or `None`.
    pub fn trap(&self) -> Option<&Trap>
    {
        match self
        {
            State::Trapped(t) => Some(t),
            _ => None,
        }
    }
}

/// The result of one op.
type Step = Result<(), TrapKind>;

/// A machine that runs a module one op at a time. It owns the module and
/// keeps what print ops write, so a caller can hold it, look at its state
/// between ops, and clone it to go back later.
#[derive(Debug, Clone, Builder)]
#[builder(start_fn(vis = ""))]
pub struct Machine
{
    /// The module.
    module: Module,
    /// The limits.
    options: RunOptions,
    /// The static block of each global slot.
    #[builder(default)]
    globals: Vec<u64>,
    /// The frozen static block of each static text of the module.
    #[builder(default)]
    texts: Vec<u64>,
    /// The frozen static block of each static list of the module.
    #[builder(default)]
    seqs: Vec<u64>,
    /// The operand stack.
    #[builder(default)]
    stack: Vec<Value>,
    /// The locals of the calls in progress.
    #[builder(default)]
    slots: usize,
    /// The calls in progress, innermost last.
    #[builder(default)]
    frames: Vec<Frame>,
    /// The number of ops run.
    #[builder(default)]
    steps: u64,
    /// The most stack slots in use at once so far: the locals of the calls
    /// and the operand stack.
    #[builder(default)]
    peak_stack: usize,
    /// The function and op index of the op that ran last.
    at: (u32, u32),
    /// What print ops wrote and no one took.
    #[builder(default)]
    out: String,
    /// What the program wrote to standard error and no one took.
    #[builder(default)]
    err: String,
    /// Whether the last op found no input so far and waits for some.
    #[builder(default)]
    waiting: bool,
    /// The world the host functions reach: one in storage unless the run is
    /// given another, such as the terminal.
    #[builder(default = Box::new(MemWorld::default()))]
    world: Box<dyn World>,
    /// The rights of the run: none unless the run is given them.
    #[builder(default)]
    gate: Gate,
    /// The C functions of the program, linked on the first call of one; a
    /// build that cannot call C never links them.
    #[builder(skip)]
    #[cfg_attr(
        not(all(feature = "ffi", not(target_arch = "wasm32"))),
        allow(dead_code)
    )]
    linked: Option<std::sync::Arc<ffi::Linked>>,
    /// The functions of the program C can call back.
    #[builder(skip)]
    #[cfg_attr(
        not(all(feature = "ffi", not(target_arch = "wasm32"))),
        allow(dead_code)
    )]
    callbacks: ffi::Callbacks,
    /// The blocks let go and still to free, each with its cell count and
    /// kind; the outermost drop frees them in a loop.
    #[builder(default)]
    freeing: Vec<(u64, u64, DataKind)>,
    /// Whether a drop is freeing the queue, so an inner drop just queues.
    #[builder(default)]
    draining: bool,
    /// The blocks a release left held that can be part of a ring, for the
    /// ring collector.
    #[builder(default)]
    candidates: Vec<u64>,
    /// What the ring collector keeps between collections: the octets that
    /// wait, the threshold, and whether the program paused it.
    #[builder(default)]
    rings: collector::Rings,
    /// Whether each kind of block can be part of a ring, worked out once; a
    /// program has few kinds of block, so a list serves.
    #[builder(default)]
    ring_kinds: Vec<(DataKind, bool)>,
    /// The threads the program started, and their turns.
    #[builder(default)]
    threads: threads::Threads,
    /// The static data, the stack region and the heap.
    mem: Mem,
    /// The variable of each stack and static block, at the block start.
    /// It outlives the block, so a trap can still name the variable.
    #[builder(default)]
    owners: BTreeMap<u64, Owner>,
    /// Where the run stands.
    #[builder(default = State::Running)]
    state: State,
}

/// The addresses of the locals of a new call and the blocks those take, or
/// the trap.
type Taken = Result<(Vec<u64>, Vec<u64>), TrapKind>;

/// What a block holds, as the text of a trap.
///
/// # Arguments
///
/// * `held` - What the block holds.
///
/// # Returns
///
/// The text.
fn held_text(held: Held) -> String
{
    let text = match held
    {
        Held::Local { name, func } => t!("vm.trap.stack_of", name = name, func = func),
        Held::Global { name } => t!("vm.trap.global", name = name),
        Held::Frame { func } => t!("vm.trap.frame_of", func = func),
        Held::Globals => t!("vm.trap.globals"),
        Held::Text(n) => t!("vm.trap.static_text", n = n),
        Held::Seq(n) => t!("vm.trap.static_list", n = n),
    };
    text.into_owned()
}

/// A malformed-ops trap.
///
/// # Arguments
///
/// * `reason` - What is wrong.
///
/// # Returns
///
/// The trap kind.
fn malformed(reason: &str) -> TrapKind
{
    TrapKind::Malformed { reason: reason.to_string() }
}

/// The trap for an error of an operation on values.
///
/// # Arguments
///
/// * `e` - The error.
///
/// # Returns
///
/// The trap kind.
/// The trap of an operator that failed: an overflow names the operator and
/// the kind; each other failure gives the trap of [`eval_trap`].
///
/// # Arguments
///
/// * `e` - The failure.
/// * `op` - The name of the operator.
/// * `operand` - An operand, which gives the kind.
///
/// # Returns
///
/// The trap.
fn overflow_trap(e: EvalError, op: &'static str, operand: Value) -> TrapKind
{
    ret_if!(e != EvalError::Overflow, eval_trap(e));
    TrapKind::Overflow { op: op.to_string(), kind: operand.kind().name() }
}

fn eval_trap(e: EvalError) -> TrapKind
{
    match e
    {
        EvalError::ZeroDivisor => TrapKind::ZeroDivisor,
        EvalError::ShiftTooFar { distance, bits } =>
        {
            TrapKind::ShiftTooFar { distance, bits }
        }
        EvalError::Overflow => malformed("checked overflow at run time"),
        EvalError::Mismatch => malformed("operands do not suit the op"),
    }
}

/// Add a line to the output.
///
/// # Arguments
///
/// * `out` - The output.
/// * `line` - The line without its break.
fn write_line(out: &mut String, line: &str)
{
    out.push_str(line);
    out.push('\n');
}

impl Machine
{
    /// Make a machine at the first op of the main function. A depth limit
    /// of zero traps here.
    ///
    /// # Arguments
    ///
    /// * `module` - The module.
    /// * `options` - The limits.
    ///
    /// # Returns
    ///
    /// The machine.
    pub fn new(module: Module, options: RunOptions) -> Self
    {
        let main = module.main;
        let mut mem = Mem::new(module.platform_bits, options.max_heap);
        mem.set_fn_names(module.funcs.iter().map(|f| f.name.clone()).collect());
        #[rustfmt::skip]
        let mut machine = Machine::builder().module(module).options(options)
            .at((main, 0)).mem(mem).build();
        let placed = machine.place_globals().and_then(|()| machine.place_texts());
        let placed = placed.and_then(|()| machine.place_seqs());
        machine.mem.open_stack(options.max_stack);
        machine.threads.shuffle(options.shuffle);
        let entered = placed.and_then(|()| machine.enter(main));
        do_if!(let Err(kind) = entered, machine.state = State::Trapped(machine.trap(kind)));
        machine.raise_peak();
        machine
    }

    /// Go on with a new module on the state of a run that finished, as a REPL
    /// session does with each chunk: the heap, the world, the rights, the
    /// threads and the closures remain; each global of the new module takes
    /// over the block of an old one or gets a new block; the static texts and
    /// lists of the new module get blocks of their own, while the old ones
    /// remain for the values that point at them. The run starts at the first
    /// op of the main function.
    ///
    /// # Arguments
    ///
    /// * `module` - The new module.
    /// * `kept` - For each global of the new module, the old global whose block
    ///   it takes over, or `None` for a new block.
    pub fn go_on(&mut self, module: Module, kept: &[Option<u32>])
    {
        let old = std::mem::take(&mut self.globals);
        let main = module.main;
        self.mem.set_fn_names(module.funcs.iter().map(|f| f.name.clone()).collect());
        self.module = module;
        (self.texts, self.seqs) = (Vec::new(), Vec::new());
        // The blocks of calls name functions of the old module.
        self.owners.retain(|_, o| o.func.is_none());
        let held = |k: &Option<u32>| k.and_then(|i| old.get(i as usize).copied());
        let placed =
            (0..).zip(kept).try_for_each(|(n, k)| self.take_global(n, held(k)));
        let placed = placed.and_then(|()| self.place_texts());
        let placed = placed.and_then(|()| self.place_seqs());
        (self.frames, self.stack, self.slots) = (Vec::new(), Vec::new(), 0);
        (self.steps, self.at, self.waiting) = (0, (main, 0), false);
        (self.out, self.err) = (String::new(), String::new());
        self.state = State::Running;
        self.linked = None;
        let entered = placed.and_then(|()| self.enter(main));
        do_if!(let Err(kind) = entered, self.state = State::Trapped(self.trap(kind)));
        self.raise_peak();
    }

    /// Give one global of a run that goes on its block: the block of an old
    /// global, or a new one.
    ///
    /// # Arguments
    ///
    /// * `n` - The slot index.
    /// * `held` - The block of the old global it takes over.
    ///
    /// # Returns
    ///
    /// `Ok`, or `StaticFull` when the address space has no room.
    fn take_global(&mut self, n: u32, held: Option<u64>) -> Step
    {
        let Some(addr) = held
        else
        {
            let kind = self.module.globals[n as usize].kind;
            return self
                .place_global(n, u64::from(kind.size(self.module.platform_bits)));
        };
        self.owners.insert(addr, Owner::builder().slot(n).build());
        self.globals.push(addr);
        Ok(())
    }

    /// Give the globals their static room, before the stack region opens.
    ///
    /// # Returns
    ///
    /// `Ok`, or `StaticFull` when the address space has no room.
    fn place_globals(&mut self) -> Step
    {
        let platform = self.module.platform_bits;
        ret_if!(self.options.frames == FrameMode::Packed, self.pack_globals());
        let sizes: Vec<u64> = self
            .module
            .globals
            .iter()
            .map(|s| u64::from(s.kind.size(platform)))
            .collect();
        (0..).zip(sizes).try_for_each(|(n, size)| self.place_global(n, size))
    }

    /// Give each static text a frozen static block, before the stack region
    /// opens. Each literal of one text shares its block.
    ///
    /// # Returns
    ///
    /// `Ok`, or `StaticFull` when the address space has no room.
    fn place_texts(&mut self) -> Step
    {
        for text in &self.module.texts
        {
            let size = text.len() as u64;
            let made = self.mem.place_frozen(text.as_bytes());
            self.texts.push(made.ok_or(TrapKind::StaticFull { size })?);
        }
        Ok(())
    }

    /// Give each static list a frozen static block, after the static texts
    /// its cells can point at and before the stack region opens. A cell
    /// that is a plain list points at an earlier static list.
    ///
    /// # Returns
    ///
    /// `Ok`, or `StaticFull` when the address space has no room.
    fn place_seqs(&mut self) -> Step
    {
        let text_lens: Vec<u64> =
            self.module.texts.iter().map(|t| t.len() as u64).collect();
        let seq_lens: Vec<u64> =
            self.module.seqs.iter().map(|s| s.cells.len() as u64).collect();
        for seq in &self.module.seqs
        {
            #[rustfmt::skip]
            let placed = Placed::builder().texts(&self.texts).text_lens(&text_lens)
                .seqs(&self.seqs).seq_lens(&seq_lens).platform(self.module.platform_bits).build();
            let raw =
                seq_octets(seq, placed).ok_or_else(|| malformed("bad static list"))?;
            let size = raw.len() as u64;
            let made = tern!(size == 0, Some(0), self.mem.place_frozen(&raw));
            self.seqs.push(made.ok_or(TrapKind::StaticFull { size })?);
        }
        Ok(())
    }

    /// Give one global a static block.
    ///
    /// # Arguments
    ///
    /// * `n` - The slot index.
    /// * `size` - The octet count.
    ///
    /// # Returns
    ///
    /// `Ok`, or `StaticFull` when the address space has no room.
    fn place_global(&mut self, n: u32, size: u64) -> Step
    {
        let made = self.mem.alloc(size, Origin::Static, 0);
        let addr = made.ok_or(TrapKind::StaticFull { size })?;
        self.owners.insert(addr, Owner::builder().slot(n).build());
        self.globals.push(addr);
        Ok(())
    }

    /// Give each global its place in one static block.
    ///
    /// # Returns
    ///
    /// `Ok`, or `StaticFull` when the address space has no room.
    fn pack_globals(&mut self) -> Step
    {
        let (offsets, size) = packed(&self.module.globals, self.module.platform_bits);
        ret_if!(offsets.is_empty(), Ok(()));
        let made = self.mem.alloc(size, Origin::Static, 0);
        let base = made.ok_or(TrapKind::StaticFull { size })?;
        self.owners.insert(base, Owner::builder().build());
        self.globals = offsets.iter().map(|o| base + o).collect();
        Ok(())
    }

    /// Raise the peak of the stack to the slots in use now.
    fn raise_peak(&mut self)
    {
        let slots = self.slots + self.stack.len();
        self.peak_stack = self.peak_stack.max(slots);
    }

    /// Run one op. Once the run is finished or trapped, this does nothing.
    ///
    /// # Returns
    ///
    /// Where the run stands.
    pub fn step(&mut self) -> &State
    {
        ret_if!(!self.running(), &self.state);
        let ran = self.fetch().and_then(|()| self.take_turns());
        self.state = match ran
        {
            Err(kind) =>
            {
                let trap = self.trap(kind);
                self.thread_trapped(trap)
            }
            Ok(()) if self.frames.is_empty() => State::Finished,
            Ok(()) if self.waiting => State::Waiting,
            Ok(()) => State::Running,
        };
        self.raise_peak();
        &self.state
    }

    /// Run one op; a call runs to its return.
    ///
    /// # Returns
    ///
    /// Where the run stands.
    pub fn step_over(&mut self) -> &State
    {
        let depth = self.frames.len();
        let call = matches!(self.next_op(), Some(Op::Call(_) | Op::CallValue(_)));
        self.step();
        do_while!(call && self.running() && self.frames.len() > depth, let _ = self.step());
        &self.state
    }

    /// Run until the innermost call returns.
    ///
    /// # Returns
    ///
    /// Where the run stands.
    pub fn step_out(&mut self) -> &State
    {
        let depth = self.frames.len();
        do_while!(self.running() && self.frames.len() >= depth, let _ = self.step());
        &self.state
    }

    /// Run until the next op is one of `stops`, the run ends, or the op
    /// budget of the limits runs out. At least one op runs, so a run can go
    /// on from a stop.
    ///
    /// # Arguments
    ///
    /// * `stops` - Function and op index pairs to stop at.
    ///
    /// # Returns
    ///
    /// Where the run stands.
    pub fn run_until(&mut self, stops: &[(u32, u32)]) -> &State
    {
        let stopped = |m: &Self| m.position().is_some_and(|p| stops.contains(&p));
        self.step();
        do_while!(self.running() && !stopped(self), let _ = self.step());
        &self.state
    }

    /// Where the run stands.
    ///
    /// # Returns
    ///
    /// The state.
    pub fn state(&self) -> &State { &self.state }

    /// Whether ops remain to run.
    ///
    /// # Returns
    ///
    /// `true` while the run is neither finished nor trapped.
    pub fn running(&self) -> bool { self.state == State::Running }

    /// The function and op index of the next op; after a trap, of the op
    /// that trapped.
    ///
    /// # Returns
    ///
    /// The place, or `None` once the run is finished.
    pub fn position(&self) -> Option<(u32, u32)>
    {
        match self.state
        {
            State::Trapped(_) => Some(self.at),
            State::Finished => None,
            State::Running | State::Waiting =>
            {
                self.frames.last().map(|f| (f.func, f.pc))
            }
        }
    }

    /// The next op to run.
    ///
    /// # Returns
    ///
    /// The op, or `None` once the run has ended.
    pub fn next_op(&self) -> Option<Op>
    {
        ret_if!(!self.running(), None);
        let (func, pc) = self.position()?;
        self.module.funcs.get(func as usize)?.code.get(pc as usize).copied()
    }

    /// The calls in progress, innermost last.
    ///
    /// # Returns
    ///
    /// The frames.
    pub fn frames(&self) -> &[Frame] { &self.frames }

    /// The operand stack, top last.
    ///
    /// # Returns
    ///
    /// The values.
    pub fn stack(&self) -> &[Value] { &self.stack }

    /// The blocks of the locals of one call, parameters first.
    ///
    /// # Arguments
    ///
    /// * `frame` - The index in [`Machine::frames`].
    ///
    /// # Returns
    ///
    /// The block starts; none for a frame that is not there.
    pub fn locals(&self, frame: usize) -> &[u64]
    {
        self.frames.get(frame).map_or(&[], |f| &f.locals)
    }

    /// The blocks of the global slots.
    ///
    /// # Returns
    ///
    /// The block starts.
    pub fn globals(&self) -> &[u64] { &self.globals }

    /// Give the start block the arguments and the environment of the run:
    /// each text gets a heap block of its own, and each list one more, which
    /// the hidden globals of the start block own. Call it before the first
    /// step; without it, both lists are blank. A list with no room on the
    /// heap traps the run.
    ///
    /// # Arguments
    ///
    /// * `host` - The arguments and the environment.
    pub fn set_host(&mut self, host: &HostData)
    {
        let links = self.module.host;
        let env = links.env.map(|_| self.allowed_env(&host.env));
        let env = match env
        {
            Some(Err(kind)) => return self.state = State::Trapped(self.trap(kind)),
            Some(Ok(env)) => env,
            None => Vec::new(),
        };
        let lists = [(links.args, &host.args), (links.env, &env)];
        let mut lists = lists.into_iter().filter_map(|(g, texts)| Some((g?, texts)));
        let placed = lists.try_for_each(|(g, t)| self.place_texts_in(g, t));
        do_if!(let Err(kind) = placed, self.state = State::Trapped(self.trap(kind)));
    }

    /// The exit code the start block chose: the lowest 8 bits of its result.
    ///
    /// # Returns
    ///
    /// The code, or `None` when the program has no start block with a result
    /// or the run did not finish.
    pub fn exit_code(&self) -> Option<u8>
    {
        ret_if!(self.state != State::Finished, None);
        ret_if!(self.threads.lost_trap(), Some(1));
        let g = self.module.host.exit? as usize;
        let value =
            self.mem.load(*self.globals.get(g)?, self.module.globals.get(g)?.kind);
        let raw = tern!(let Ok(Value::Int { raw, .. }) = value, raw, 0);
        Some((raw & 0xFF) as u8)
    }

    /// The traps that ended threads while the program went on, each with the
    /// number of its thread.
    ///
    /// # Returns
    ///
    /// The traps, in thread order.
    pub fn thread_traps(&self) -> Vec<(usize, &Trap)> { self.threads.traps() }

    /// The threads that stopped at a trap while the program went on, in the
    /// order they stopped, each with its trap.
    ///
    /// # Arguments
    ///
    /// * `from` - The count of stops to skip, the ones told before.
    ///
    /// # Returns
    ///
    /// The thread numbers and their traps.
    pub fn thread_stops(&self, from: usize) -> impl Iterator<Item = (usize, &Trap)>
    {
        let stopped = self.threads.stopped().iter().skip(from);
        stopped.filter_map(|&n| self.threads.trap_of(n).map(|t| (n, t)))
    }

    /// The count of threads that stopped at a trap so far.
    ///
    /// # Returns
    ///
    /// The count.
    pub fn thread_stop_count(&self) -> usize { self.threads.stopped().len() }

    /// Put a plain list of texts in a global, each text and the list in a
    /// heap block of its own.
    ///
    /// # Arguments
    ///
    /// * `global` - The index of the global.
    /// * `texts` - The texts.
    ///
    /// # Returns
    ///
    /// `Ok`, or `OutOfMem` when the heap has no room.
    fn place_texts_in(&mut self, global: u32, texts: &[String]) -> Step
    {
        let slot = self.globals.get(global as usize).copied();
        let slot = slot.ok_or_else(|| malformed("no host global"))?;
        self.place_text_list(slot, texts)
    }

    /// Put a plain list of texts at an address, each text and the list in a
    /// heap block of its own.
    ///
    /// # Arguments
    ///
    /// * `slot` - Where the header of the list goes.
    /// * `texts` - The texts.
    ///
    /// # Returns
    ///
    /// `Ok`, or `OutOfMem` when the heap has no room.
    pub(crate) fn place_text_list(&mut self, slot: u64, texts: &[String]) -> Step
    {
        let stride = u64::from(DataKind::TEXT.size(self.module.platform_bits));
        let count = texts.len() as u64;
        let size = count * stride;
        ret_if!(size == 0, Ok(()));
        let block = self.mem.alloc(size, Origin::Heap, 0);
        let block = block.ok_or(TrapKind::OutOfMem { size })?;
        self.mem.set_kind(block, DataKind::TEXT);
        (0..)
            .zip(texts)
            .try_for_each(|(i, t)| self.place_text(block + i * stride, t))?;
        self.write_text(slot, block, count, size)
    }

    /// Put one text in a heap block of its own and write its header.
    ///
    /// # Arguments
    ///
    /// * `at` - Where the header goes.
    /// * `text` - The text.
    ///
    /// # Returns
    ///
    /// `Ok`, or `OutOfMem` when the heap has no room.
    fn place_text(&mut self, at: u64, text: &str) -> Step
    {
        let size = text.len() as u64;
        ret_if!(size == 0, self.write_text(at, 0, 0, 0));
        let block = self.mem.alloc(size, Origin::Heap, 0);
        let block = block.ok_or(TrapKind::OutOfMem { size })?;
        self.mem.fill_block(block, text.as_bytes())?;
        self.write_text(at, block, size, size)
    }

    /// What print ops wrote and no one took.
    ///
    /// # Returns
    ///
    /// The text.
    pub fn output(&self) -> &str { &self.out }

    /// What the program wrote to standard error and no one took.
    ///
    /// # Returns
    ///
    /// The text.
    pub fn errors(&self) -> &str { &self.err }

    /// Give the host functions another world, such as the terminal.
    ///
    /// # Arguments
    ///
    /// * `world` - The world.
    pub fn set_world(&mut self, world: Box<dyn World>) { self.world = world; }

    /// Give the run its rights, before [`Machine::set_host`].
    ///
    /// # Arguments
    ///
    /// * `gate` - The rights, the asker and the folder of relative paths.
    pub fn set_gate(&mut self, gate: Gate) { self.gate = gate; }

    /// The rights of the run.
    ///
    /// # Returns
    ///
    /// The gate.
    pub fn gate(&self) -> &Gate { &self.gate }

    /// The environment the start block gets: each variable with the env
    /// right, the variables it names with a list of them, else asked for.
    ///
    /// # Arguments
    ///
    /// * `env` - Each variable, `NAME=VALUE`.
    ///
    /// # Returns
    ///
    /// The variables, or the trap of a denied environment.
    fn allowed_env(&mut self, env: &[String]) -> Result<Vec<String>, TrapKind>
    {
        if let Grant::Some(names) = &self.gate.grants.env
        {
            let named = |v: &&String| {
                v.split('=').next().is_some_and(|n| names.iter().any(|x| x == n))
            };
            return Ok(env.iter().filter(named).cloned().collect());
        }
        let denied =
            TrapKind::PermissionDenied { right: Right::Env, subject: String::new() };
        self.gate.check(Right::Env, "").map_err(|_| denied)?;
        Ok(env.to_vec())
    }

    /// Run a C call the run holds the right for.
    ///
    /// # Arguments
    ///
    /// * `call` - The index of the C call.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap of the call or of a denial.
    fn allowed_foreign(&mut self, call: u32) -> Step
    {
        let name = self.foreign_name(call);
        let denied =
            TrapKind::PermissionDenied { right: Right::Ffi, subject: name.clone() };
        self.gate.check(Right::Ffi, &name).map_err(|_| denied)?;
        self.foreign(call)
    }

    /// Give standard input a line, as a terminal does when it is entered, and
    /// go on with a run that waits for one.
    ///
    /// # Arguments
    ///
    /// * `text` - The text, with its line break.
    pub fn give_input(&mut self, text: &str)
    {
        self.world.give_input(text);
        self.resume();
    }

    /// Close standard input, so the read that waits and each later one fail
    /// with the end of the input, and go on with a run that waits.
    pub fn close_input(&mut self)
    {
        self.world.close_input();
        self.resume();
    }

    /// Whether the run waits for a line of standard input.
    ///
    /// # Returns
    ///
    /// `true` while it waits.
    pub fn waiting(&self) -> bool { self.state == State::Waiting }

    /// Go on with a run that waits for input.
    fn resume(&mut self)
    {
        ret_if!(self.state != State::Waiting);
        self.waiting = false;
        self.state = State::Running;
    }

    /// Take what print ops wrote so far.
    ///
    /// # Returns
    ///
    /// The text; the machine keeps none of it.
    pub fn take_output(&mut self) -> String { std::mem::take(&mut self.out) }

    /// The number of ops run.
    ///
    /// # Returns
    ///
    /// The count.
    pub fn steps(&self) -> u64 { self.steps }

    /// The most stack slots in use at once so far: the locals of the calls
    /// and the operand stack; returns leave it.
    ///
    /// # Returns
    ///
    /// The slots.
    pub fn peak_stack(&self) -> usize { self.peak_stack }

    /// The static data, the stack region and the heap.
    ///
    /// # Returns
    ///
    /// The address space.
    pub fn mem(&self) -> &Mem { &self.mem }

    /// The heap blocks never freed.
    ///
    /// # Returns
    ///
    /// The start and length of each live heap block, in address order.
    pub fn leaks(&self) -> Vec<(u64, u64)> { self.mem.leaks() }

    /// The module the machine runs.
    ///
    /// # Returns
    ///
    /// The module.
    pub fn module(&self) -> &Module { &self.module }

    /// The limits of the run.
    ///
    /// # Returns
    ///
    /// The limits.
    pub fn options(&self) -> RunOptions { self.options }

    /// What a stack or static block holds, or held last.
    ///
    /// # Arguments
    ///
    /// * `start` - The start of the block.
    ///
    /// # Returns
    ///
    /// The variables, named; `None` when no variable ever started there.
    pub fn owner(&self, start: u64) -> Option<Held<'_>>
    {
        let text = self.texts.iter().position(|a| *a == start);
        ret_if!(let Some(n) = text, Some(Held::Text(n as u32)));
        let seq = self.seqs.iter().position(|a| *a == start && start != 0);
        ret_if!(let Some(n) = seq, Some(Held::Seq(n as u32)));
        let owner = self.owners.get(&start)?;
        let func = owner.func.and_then(|f| self.module.funcs.get(f as usize));
        let slots = func.map_or(&self.module.globals, |f| &f.locals);
        let named = |n: u32| slots.get(n as usize).map_or("?", |s| s.name.as_str());
        let name = owner.slot.map(named);
        let held = match (func, name)
        {
            (Some(f), Some(name)) => Held::Local { name, func: &f.name },
            (None, Some(name)) => Held::Global { name },
            (Some(f), None) => Held::Frame { func: &f.name },
            (None, None) => Held::Globals,
        };
        Some(held)
    }

    /// The kind of the variable a block holds, or held last.
    ///
    /// # Arguments
    ///
    /// * `start` - The start of the block.
    ///
    /// # Returns
    ///
    /// The kind; `None` for a heap block, or a packed block that holds
    /// several variables.
    pub fn held_kind(&self, start: u64) -> Option<DataKind>
    {
        let owner = self.owners.get(&start)?;
        let func = owner.func.and_then(|f| self.module.funcs.get(f as usize));
        let slots = func.map_or(&self.module.globals, |f| &f.locals);
        slots.get(owner.slot? as usize).map(|s| s.kind)
    }

    /// The variables a packed block holds, or held last, in offset order.
    ///
    /// # Arguments
    ///
    /// * `start` - The start of the block.
    ///
    /// # Returns
    ///
    /// The variables; `None` for a block that holds one variable or none,
    /// such as each block of a checked run.
    pub fn packed_vars(&self, start: u64) -> Option<Vec<PackedVar<'_>>>
    {
        let owner = self.owners.get(&start).filter(|o| o.slot.is_none())?;
        let func = owner.func.and_then(|f| self.module.funcs.get(f as usize));
        let slots = func.map_or(&self.module.globals, |f| &f.locals);
        let platform = self.module.platform_bits;
        let (offsets, _) = packed(slots, platform);
        let vars = slots.iter().zip(offsets).map(|(s, o)| packed_var(s, o, platform));
        Some(vars.collect())
    }

    /// Place a trap at the op that ran last.
    ///
    /// # Arguments
    ///
    /// * `kind` - The reason the program stopped.
    ///
    /// # Returns
    ///
    /// The trap.
    fn trap(&self, kind: TrapKind) -> Trap
    {
        let (func, pc) = self.at;
        let block = kind.addr().and_then(|a| self.block_text(a));
        #[rustfmt::skip]
        let trap = Trap::builder().kind(kind).func(self.func_name(func)).pc(pc)
            .maybe_block(block).frames(self.trap_frames()).build();
        trap
    }

    /// The calls in progress: the op that ran last, then each caller at the
    /// op of its call, which comes just before the op it goes on with.
    ///
    /// # Returns
    ///
    /// The calls, the one that ran first.
    fn trap_frames(&self) -> Vec<TrapFrame>
    {
        let (func, pc) = self.at;
        let callers = self.frames.iter().rev().skip(1);
        let callers = callers.map(|f| self.trap_frame(f.func, f.pc.saturating_sub(1)));
        std::iter::once(self.trap_frame(func, pc)).chain(callers).collect()
    }

    /// One call in progress, with the source region of its op.
    ///
    /// # Arguments
    ///
    /// * `func` - The function index.
    /// * `pc` - The op index.
    ///
    /// # Returns
    ///
    /// The call.
    fn trap_frame(&self, func: u32, pc: u32) -> TrapFrame
    {
        let spans = self.module.funcs.get(func as usize).map(|f| f.spans.as_slice());
        let span = spans.and_then(|s| s.get(pc as usize)).copied();
        #[rustfmt::skip]
        let frame = TrapFrame::builder().func(self.func_name(func)).pc(pc)
            .maybe_span(span).added(func == self.module.main).build();
        frame
    }

    /// The name of a function.
    ///
    /// # Arguments
    ///
    /// * `func` - The function index.
    ///
    /// # Returns
    ///
    /// The name as written (with no mark of a round or of the kinds of a
    /// generic), or `?` for an index with no function.
    fn func_name(&self, func: u32) -> &str
    {
        self.module.funcs.get(func as usize).map_or("?", |f| shown_name(&f.name))
    }

    /// Describe the block an address falls in, or ends just before.
    ///
    /// # Arguments
    ///
    /// * `addr` - The address.
    ///
    /// # Returns
    ///
    /// The start, size and origin of the block, with the function that
    /// made a cell; `None` when the address is outside each block.
    fn block_text(&self, addr: u64) -> Option<String>
    {
        let block = self.mem.block_near(addr)?;
        let named = self.owner(block.start).map(held_text);
        let origin = named.unwrap_or_else(|| <&str>::from(block.origin).to_string());
        let (start, size) = (hex(block.start), block.len);
        Some(
            t!("vm.trap.block", start = start, size = size, origin = origin)
                .into_owned(),
        )
    }

    /// Run the next op of the innermost call.
    ///
    /// # Returns
    ///
    /// `Ok`, or the reason the program stops.
    fn fetch(&mut self) -> Step
    {
        self.steps += 1;
        let limit = self.options.max_steps.filter(|max| self.steps > *max);
        ret_if!(let Some(steps) = limit, Err(TrapKind::StepLimit { steps }));
        let frame = self.frames.last_mut().ok_or_else(|| malformed("no call"))?;
        let code = &self.module.funcs[frame.func as usize].code;
        let op = code.get(frame.pc as usize).copied();
        self.at = (frame.func, frame.pc);
        frame.pc += 1;
        self.exec(op.ok_or_else(|| malformed("ran past the last op"))?)
    }

    /// Run one op.
    ///
    /// # Arguments
    ///
    /// * `op` - The op.
    ///
    /// # Returns
    ///
    /// `Ok`, or the reason the program stops.
    fn exec(&mut self, op: Op) -> Step
    {
        match op
        {
            Op::Push(v) => self.push(v),
            Op::LocalAddr(n) => self.local_addr(n),
            Op::LocalRef(n) => self.local_ref(n),
            Op::ResultAddr => self.result_addr(),
            Op::Host(func) => self.host(func),
            Op::Foreign(func) => self.allowed_foreign(func),
            Op::GlobalAddr(n) => self.global_addr(n),
            Op::Prefix(op) => self.prefix(op),
            Op::Infix(op) => self.infix(op),
            Op::Wrap(op) =>
            {
                let (r, l) = (self.pop()?, self.pop()?);
                let platform = self.module.platform_bits;
                self.push(infix_wrapping(op, l, r, platform).map_err(eval_trap)?)
            }
            Op::Compare(op) => self.compare(op),
            Op::Convert(kind) => self.convert(kind),
            Op::Jump(t) => self.goto(t),
            Op::JumpIfFalse(t) => self.branch(t, false),
            Op::JumpIfTrue(t) => self.branch(t, true),
            Op::JumpTable(rows) => self.jump_table(rows),
            Op::Call(f) => self.enter(f),
            Op::Spawn(f) => self.spawn(f),
            Op::Wait(kind) => self.wait(kind),
            Op::PipeNew(room) => self.pipe_new(room),
            Op::PipeSend(kind) => self.pipe_send(kind),
            Op::PipeReceive(kind) => self.pipe_receive(kind),
            Op::PipeClose => self.pipe_close(),
            Op::Sleep => self.sleep(),
            Op::Select { arms, timed, idle } => self.select(arms, timed, idle),
            Op::Lock => self.lock(),
            Op::AtomicAdd(kind, sub) =>
            {
                let v = self.pop()?;
                let at = self.pop_ptr("atomic_add")?;
                let old = self.mem.load(at, kind)?;
                let op = tern!(sub, InfixOp::Sub, InfixOp::Add);
                let platform = self.module.platform_bits;
                let new = infix_wrapping(op, old, v, platform).map_err(eval_trap)?;
                self.mem.store(at, new)
            }
            Op::AtomicCas(kind) =>
            {
                let (new, expected) = (self.pop()?, self.pop()?);
                let at = self.pop_ptr("atomic_cas")?;
                let old = self.mem.load(at, kind)?;
                // The VM runs one thread at a time, so the test and the set are
                // one step.
                do_if!(old == expected, self.mem.store(at, new)?);
                self.push(old)
            }
            Op::Unlock => self.unlock(),
            Op::FnAddr(f) => self.push(Value::Ptr(u64::from(f) + 1)),
            Op::CallValue(n) => self.call_value(n),
            Op::Closure { func, record } => self.closure(func, record),
            Op::Ret => self.leave(),
            Op::Print => self.print(),
            Op::PrintEnum(kind) =>
            {
                let v = self.pop()?;
                let line = shown_text(&self.mem, v, kind)?;
                write_line(&mut self.out, &line);
                Ok(())
            }
            Op::PrintText(i) => self.print_text(i),
            Op::Pop => self.pop().map(drop),
            Op::Trap(TrapCode::StepNotPositive) => Err(TrapKind::StepNotPositive),
            Op::Load(kind) => self.load(kind),
            Op::Store(_) => self.store(),
            Op::Take(kind) => self.take(kind),
            Op::PtrAdd(stride) => self.ptr_add(stride),
            Op::PtrSub(stride) => self.ptr_sub(stride),
            Op::Alloc(stride) => self.alloc(stride),
            Op::Realloc(stride) => self.realloc(stride),
            Op::Free => self.free(),
            Op::CLeave(kind) => self.c_leave(kind),
            Op::CRevoke => self.c_revoke(),
            Op::CLoad { kind, offset } => self.c_load(kind, offset),
            Op::CStore { kind, offset } => self.c_store(kind, offset),
            Op::MemBlit(stride) => self.mem_blit(stride, false),
            Op::MemMove(stride) => self.mem_blit(stride, true),
            Op::MemFill(kind) => self.mem_fill(kind),
            Op::Dup => self.dup(),
            Op::Index { len, first } => self.index(len, first),
            Op::Blit(kind) => self.blit(kind),
            Op::Zero(kind) =>
            {
                let addr = self.pop_ptr("zero")?;
                self.mem.zero(addr, kind)
            }
            Op::ListEq(kind) => self.list_eq(kind),
            Op::Halt { cause, kind } => self.halt(cause, kind),
            Op::Rings(act) => self.rings(act),
            Op::RingStat(n) => self.ring_stat(n),
            Op::PrintList(kind) =>
            {
                let addr = self.pop_ptr("print_list")?;
                let line = list_text(&self.mem, addr, kind)?;
                write_line(&mut self.out, &line);
                Ok(())
            }
            Op::MakeSlice { stride, from } => self.make_slice(stride, from),
            Op::SliceCell { stride, first } => self.slice_cell(stride, first),
            Op::ObjectCell { stride } => self.object_cell(stride),
            Op::Text(t) => self.static_text(t),
            Op::StaticSeq(s) => self.static_seq(s),
            Op::SeqAddr(s) =>
            {
                let at = self.seqs.get(s as usize).copied();
                self.push(Value::Ptr(at.ok_or_else(|| malformed("no static list"))?))
            }
            Op::Format(f) => self.format(f),
            Op::Drop(kind) =>
            {
                let addr = self.pop_ptr("drop")?;
                self.drop_value(addr, kind)
            }
            Op::DupSeqs(kind) =>
            {
                let addr = self.pop_ptr("dup_seqs")?;
                self.dup_value(addr, kind)
            }
            Op::DeepSeqs(kind) =>
            {
                let addr = self.pop_ptr("deep_seqs")?;
                self.deep_value(addr, kind)
            }
            Op::LendSeqs(kind) =>
            {
                let addr = self.pop_ptr("lend_seqs")?;
                self.lend_value(addr, kind)
            }
            Op::Own(kind) =>
            {
                let addr = self.pop_ptr("own")?;
                self.own_value(addr, kind)
            }
            Op::ObjToPtr =>
            {
                let addr = self.pop_ptr("obj_to_ptr")?;
                let base = self.mem.load(addr, DataKind::OPAQUE)?.as_ptr().unwrap_or(0);
                do_if!(base != 0, self.mem.retain(base)?);
                self.push(Value::Ptr(base))
            }
            Op::PtrToObj =>
            {
                let base = self.pop_ptr("ptr_to_obj")?;
                let slot = self.pop_ptr("ptr_to_obj")?;
                let size = self.mem.live_block(base).map_or(0, |b| b.len);
                self.write_text(slot, base, u64::from(base != 0), size)
            }
            Op::Pin =>
            {
                let addr = self.pop_ptr("pin")?;
                let base = self.mem.load(addr, DataKind::OPAQUE)?.as_ptr().unwrap_or(0);
                do_if!(let Some(b) = self.mem.live_block_mut(base), b.pinned = true);
                Ok(())
            }
            Op::ToHeap(kind) => self.clone_to_heap(kind),
            Op::AddCell(kind) => self.add_cell(kind),
            Op::SetChar { first } => self.set_char(first),
            Op::AddText(kind) => self.add_text(kind),
            Op::InsertCell { kind, first } => self.insert_cell(kind, first),
            Op::InsertText { kind, first } => self.insert_text(kind, first),
            Op::ReplaceText { kind, chars } => self.replace_text(kind, chars),
            Op::RemoveCell(kind) =>
            {
                let at = self.pop_ptr("remove_cell")?;
                self.remove_cell(at, kind)
            }
            Op::RowFind(kind) => self.row_find(kind),
            Op::SetRow(kind) => self.set_row(kind),
            Op::RemoveRow(kind) => self.remove_row(kind),
            Op::SeqEq(kind) => self.seq_eq(kind),
            Op::CharCount => self.char_count(),
            Op::CharAt { first } => self.char_at(first),
            Op::CharAtOctet => self.char_at_octet(),
            Op::TextEq => self.text_eq(),
            Op::CheckUtf8 => self.check_utf8(),
            Op::TextEdges => self.text_edges(),
        }
    }

    /// Push a value.
    ///
    /// # Arguments
    ///
    /// * `v` - The value.
    ///
    /// # Returns
    ///
    /// `Ok`.
    fn push(&mut self, v: Value) -> Step
    {
        self.stack.push(v);
        Ok(())
    }

    /// Pop a value.
    ///
    /// # Returns
    ///
    /// The value, or a trap when the stack is blank.
    fn pop(&mut self) -> Result<Value, TrapKind>
    {
        self.stack.pop().ok_or_else(|| malformed("pop from a blank stack"))
    }

    /// Pop an address.
    ///
    /// # Arguments
    ///
    /// * `op` - The name of the op, for the trap text.
    ///
    /// # Returns
    ///
    /// The address, or a trap for another value.
    fn pop_ptr(&mut self, op: &str) -> Result<u64, TrapKind>
    {
        let v = self.pop()?;
        v.as_ptr().ok_or_else(|| malformed(&format!("{op} needs an address")))
    }

    /// Pop an integer, whatever its kind.
    ///
    /// # Arguments
    ///
    /// * `op` - The name of the op, for the trap text.
    ///
    /// # Returns
    ///
    /// The bit pattern, sign-extended for a signed kind, or a trap for
    /// another value.
    fn pop_int(&mut self, op: &str) -> Result<u128, TrapKind>
    {
        match self.pop()?
        {
            Value::Int { raw, .. } => Ok(raw),
            _ => Err(malformed(&format!("{op} needs an integer"))),
        }
    }

    /// Cut an address to the platform width.
    ///
    /// # Arguments
    ///
    /// * `addr` - The address.
    ///
    /// # Returns
    ///
    /// The address with the bits past the width dropped.
    fn wrap_addr(&self, addr: u64) -> u64
    {
        let bits = self.module.platform_bits;
        tern!(bits >= 64, addr, addr & ((1u64 << bits) - 1))
    }

    /// Pop a boolean.
    ///
    /// # Returns
    ///
    /// The boolean, or a trap for another value.
    fn pop_bool(&mut self) -> Result<bool, TrapKind>
    {
        self.pop()?.as_bool().ok_or_else(|| malformed("a jump needs a boolean"))
    }

    /// Push the address of the block of a local of the innermost call.
    ///
    /// # Arguments
    ///
    /// * `n` - The slot index.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap when the slot is out of range.
    fn local_addr(&mut self, n: u32) -> Step
    {
        let frame = self.frames.last().ok_or_else(|| malformed("no call"))?;
        let addr = frame.locals.get(n as usize).copied();
        let addr = addr.ok_or_else(|| malformed("local slot out of range"))?;
        self.push(Value::Ptr(addr))
    }

    /// Push the address a local slot holds: the caller's list or struct, for
    /// a parameter the function reads in place.
    ///
    /// # Arguments
    ///
    /// * `n` - The slot.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap the read hits.
    fn local_ref(&mut self, n: u32) -> Step
    {
        let frame = self.frames.last().ok_or_else(|| malformed("no call"))?;
        let slot = frame.locals.get(n as usize).copied();
        let slot = slot.ok_or_else(|| malformed("local slot out of range"))?;
        let held = self.mem.load(slot, DataKind::OPAQUE)?;
        self.push(held)
    }

    /// Push the address of the caller's slot for the list or struct result
    /// of the running call: the value just under its arguments.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap when the call has no such slot.
    fn result_addr(&mut self) -> Step
    {
        let frame = self.frames.last().ok_or_else(|| malformed("no call"))?;
        let below = frame.depth.checked_sub(1).and_then(|at| self.stack.get(at));
        let slot = below.and_then(|v| v.as_ptr());
        let slot = slot.ok_or_else(|| malformed("no slot for the result"))?;
        self.push(Value::Ptr(slot))
    }

    /// Push the address of the block of a global.
    ///
    /// # Arguments
    ///
    /// * `n` - The slot index.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap when the slot is out of range.
    fn global_addr(&mut self, n: u32) -> Step
    {
        let addr = self.globals.get(n as usize).copied();
        let addr = addr.ok_or_else(|| malformed("global slot out of range"))?;
        self.push(Value::Ptr(addr))
    }

    /// Work out a prefix operator on the top value.
    ///
    /// # Arguments
    ///
    /// * `op` - The operator.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap.
    fn prefix(&mut self, op: PrefixOp) -> Step
    {
        let v = self.pop()?;
        let platform = self.module.platform_bits;
        let stop = self.module.overflow == OverflowMode::Stop;
        let found =
            tern!(stop, prefix(op, v, platform), prefix_wrapping(op, v, platform));
        self.push(found.map_err(|e| overflow_trap(e, op.into(), v))?)
    }

    /// Work out an infix operator on the two top values.
    ///
    /// # Arguments
    ///
    /// * `op` - The operator.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap.
    fn infix(&mut self, op: InfixOp) -> Step
    {
        let (r, l) = (self.pop()?, self.pop()?);
        let platform = self.module.platform_bits;
        let stop = self.module.overflow == OverflowMode::Stop;
        let found =
            tern!(stop, infix(op, l, r, platform), infix_wrapping(op, l, r, platform));
        self.push(found.map_err(|e| overflow_trap(e, op.into(), l))?)
    }

    /// Compare the two top values.
    ///
    /// # Arguments
    ///
    /// * `op` - The comparison.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap.
    fn compare(&mut self, op: CmpOp) -> Step
    {
        let (r, l) = (self.pop()?, self.pop()?);
        self.push(Value::Bool(compare(op, l, r).map_err(eval_trap)?))
    }

    /// Convert the top value.
    ///
    /// # Arguments
    ///
    /// * `kind` - The target kind.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap.
    fn convert(&mut self, kind: DataKind) -> Step
    {
        let v = self.pop()?;
        let platform = self.module.platform_bits;
        self.push(convert(v, kind, platform).map_err(eval_trap)?)
    }

    /// Go to an op of the innermost call.
    ///
    /// # Arguments
    ///
    /// * `target` - The op index.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap when there is no call.
    fn goto(&mut self, target: u32) -> Step
    {
        let frame = self.frames.last_mut().ok_or_else(|| malformed("no call"))?;
        frame.pc = target;
        Ok(())
    }

    /// Pop a boolean and go to an op when it equals `when`.
    ///
    /// # Arguments
    ///
    /// * `target` - The op index.
    /// * `when` - The boolean that takes the jump.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap.
    fn branch(&mut self, target: u32, when: bool) -> Step
    {
        let taken = self.pop_bool()? == when;
        do_if!(taken, self.goto(target)?);
        Ok(())
    }

    /// Pop the row of a table and go to the `jump` op of that row, or past
    /// the table for a row outside it.
    ///
    /// # Arguments
    ///
    /// * `rows` - The count of `jump` ops after this op.
    ///
    /// # Returns
    ///
    /// `Ok`, or the reason the program stops.
    fn jump_table(&mut self, rows: u32) -> Step
    {
        let row = self.pop()?;
        ret_if!(
            !matches!(row, Value::Int { .. }),
            Err(malformed("a table needs an integer"))
        );
        let bits = unsigned_bits(row, self.module.platform_bits);
        let skip = u32::try_from(bits).unwrap_or(rows).min(rows);
        let frame = self.frames.last_mut().ok_or_else(|| malformed("no call"))?;
        frame.pc += skip;
        Ok(())
    }

    /// Take the function value from under the arguments and call the
    /// function it holds.
    ///
    /// # Arguments
    ///
    /// * `args` - The number of arguments above the value.
    ///
    /// # Returns
    ///
    /// `Ok`, `NullCall` for a value of the zero word, `Malformed` for a
    /// function that takes another count of arguments, or what entering the
    /// function gives.
    fn call_value(&mut self, args: u32) -> Step
    {
        let at = self.stack.len().checked_sub(args as usize + 1);
        let at = at.ok_or_else(|| malformed("call_value finds no function value"))?;
        let word = self
            .stack
            .remove(at)
            .as_ptr()
            .ok_or_else(|| malformed("call_value takes a function value"))?;
        ret_if!(word == 0, Err(TrapKind::NullCall));
        let record = self.mem.closure_record(word);
        let word = record.map_or(Ok(word), |r| self.mem.thunk_word(r))?;
        do_if!(let Some(r) = record, self.push(Value::Ptr(r))?);
        let f = u32::try_from(word - 1).map_err(|_| malformed("no function"))?;
        // The value can name a function of another signature in a loaded
        // artifact: it must take the arguments the call passes.
        let want = args as usize + usize::from(record.is_some());
        let takes = self.module.funcs.get(f as usize).map(|func| func.params as usize);
        ret_if!(
            takes.is_some_and(|n| n != want),
            Err(malformed("call_value passes another count of arguments"))
        );
        self.enter(f)
    }

    /// Make a closure: pop the address of its record, move the record to a
    /// new heap block and leave zeros behind, write the function value of
    /// its thunk in the first word, and push the address of the block.
    ///
    /// # Arguments
    ///
    /// * `thunk` - The index of the thunk.
    /// * `record` - The kind of the record.
    ///
    /// # Returns
    ///
    /// `Ok`, the trap a read or a write hits, or `OutOfMem`.
    fn closure(&mut self, thunk: u32, record: DataKind) -> Step
    {
        let from = self.pop_ptr("closure")?;
        self.mem.note_record(thunk, record);
        let block = self.move_record(from, record)?;
        self.mem.store(block, Value::Ptr(u64::from(thunk) + 1))?;
        self.push(Value::Ptr(block))
    }

    /// Move a closure record into a new heap block, leaving zeros behind.
    ///
    /// # Arguments
    ///
    /// * `from` - The address of the record.
    /// * `record` - Its kind.
    ///
    /// # Returns
    ///
    /// The address of the block, the trap a read hits, or `OutOfMem`.
    fn move_record(&mut self, from: u64, record: DataKind) -> Result<u64, TrapKind>
    {
        let size = u64::from(record.size(self.module.platform_bits));
        let content = self.mem.octets(from, size)?;
        let block = self.mem.alloc(size, Origin::Heap, 0);
        let block = block.ok_or(TrapKind::OutOfMem { size })?;
        self.mem.set_kind(block, record);
        self.mem.fill_block(block, &content)?;
        self.mem.zero(from, record)?;
        Ok(block)
    }

    /// The record of a closure and the kind of it, when a function value is
    /// a closure.
    ///
    /// # Arguments
    ///
    /// * `word` - The function value.
    ///
    /// # Returns
    ///
    /// The address and the kind, `None` for a function or the zero word, or the
    /// trap the read of the code word hits.
    fn record_of(&self, word: u64) -> Result<Option<(u64, DataKind)>, TrapKind>
    {
        self.mem.record_of(word)
    }

    /// Let go of the record of the closure at an address, then leave the zero
    /// word: the last holder drops its fields, the boxes of its captures,
    /// and frees it. A function,
    /// or a closure lent to a call, holds no count of a record.
    ///
    /// # Arguments
    ///
    /// * `at` - The address of the function value.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap a read or the free hits.
    fn drop_fn(&mut self, at: u64) -> Step
    {
        let word = self.mem.load(at, DataKind::OPAQUE)?.as_ptr().unwrap_or(0);
        let lent = word & 1 == 1;
        let record = tern!(lent, None, self.record_of(word)?);
        do_if!(let Some((block, kind)) = record, self.release_record(block, kind)?);
        self.mem.store(at, Value::Ptr(0))
    }

    /// Count one holder fewer of a closure record: the last holder drops its
    /// fields, the boxes of its captures, and frees it; a record still held
    /// can be part of a ring, so the collector notes it.
    ///
    /// # Arguments
    ///
    /// * `block` - The record.
    /// * `kind` - Its kind.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap a read or the free hits.
    fn release_record(&mut self, block: u64, kind: DataKind) -> Step
    {
        let last = self.mem.release(block)?;
        ret_if!(!last, self.note_candidate(block));
        self.drop_value(block, kind)?;
        self.mem.free(block)
    }

    /// Share the closure at an address: count one more holder of its record.
    /// Each duplicate runs the one closure, so its captures remain shared. A
    /// duplicate of a lent closure holds a count, so it is no longer lent.
    ///
    /// # Arguments
    ///
    /// * `at` - The address of the function value.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap a read hits.
    fn dup_fn(&mut self, at: u64) -> Step
    {
        let word = self.mem.load(at, DataKind::OPAQUE)?.as_ptr().unwrap_or(0);
        let Some((block, _)) = self.record_of(word)?
        else
        {
            return Ok(());
        };
        self.mem.retain(block)?;
        self.mem.store(at, Value::Ptr(block))
    }

    /// Lend the closure at an address to a call: set the lowest bit of the
    /// address, so a drop lets go of nothing, and a duplicate counts one more
    /// holder of the record and is no longer lent.
    ///
    /// # Arguments
    ///
    /// * `at` - The address of the function value.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap a read or the write hits.
    fn lend_fn(&mut self, at: u64) -> Step
    {
        let word = self.mem.load(at, DataKind::OPAQUE)?.as_ptr().unwrap_or(0);
        ret_if!(self.mem.closure_record(word).is_none(), Ok(()));
        self.mem.store(at, Value::Ptr(word | 1))
    }

    /// Start a call: each local takes a block of zeros in the stack region,
    /// then the arguments move from the stack into the parameters.
    ///
    /// # Arguments
    ///
    /// * `f` - The function index.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap.
    fn enter(&mut self, f: u32) -> Step
    {
        let depth = self.options.max_depth;
        ret_if!(
            self.frames.len() as u32 >= depth,
            Err(TrapKind::StackOverflow { depth })
        );
        let func = self
            .module
            .funcs
            .get(f as usize)
            .ok_or_else(|| malformed("no function"))?;
        let params = func.params as usize;
        let short = self.stack.len() < params || func.locals.len() < params;
        ret_if!(short, Err(malformed("missing arguments")));
        let platform = self.module.platform_bits;
        let packed = tern!(
            self.options.frames == FrameMode::Packed,
            Some(packed(&func.locals, platform)),
            None
        );
        let sizes: Vec<u64> =
            func.locals.iter().map(|s| u64::from(s.kind.size(platform))).collect();
        let kinds: Vec<DataKind> = func.locals.iter().map(|s| s.kind).collect();
        let sp = self.mem.stack_top();
        let (locals, blocks) = match packed
        {
            Some((offsets, size)) => self.take_frame(f, &offsets, size)?,
            None => self.take_blocks(f, &sizes)?,
        };
        let args = self.stack.split_off(self.stack.len() - params);
        let mut passed = locals.iter().zip(args).zip(kinds);
        passed.try_for_each(|((a, v), kind)| self.pass(*a, v, kind))?;
        let depth = self.stack.len();
        self.slots += locals.len();
        #[rustfmt::skip]
        self.frames.push(Frame::builder().func(f).pc(0).depth(depth).locals(locals)
            .blocks(blocks).sp(sp).build());
        Ok(())
    }

    /// Take one block of the stack region for each local of a new call,
    /// packed at their offsets.
    ///
    /// # Arguments
    ///
    /// * `f` - The function index.
    /// * `offsets` - The offset of each local.
    /// * `size` - The octet count of the block.
    ///
    /// # Returns
    ///
    /// The address of each local and the block, or `StackFull`.
    fn take_frame(&mut self, f: u32, offsets: &[u64], size: u64) -> Taken
    {
        ret_if!(offsets.is_empty(), Ok((Vec::new(), Vec::new())));
        let made = self.mem.push_stack(size, self.frames.len() + 1);
        let base = made.ok_or(TrapKind::StackFull { size })?;
        self.owners.insert(base, Owner::builder().func(f).build());
        Ok((offsets.iter().map(|o| base + o).collect(), vec![base]))
    }

    /// Take a block of the stack region for each local of a new call. When
    /// one does not fit, the blocks taken so far go back.
    ///
    /// # Arguments
    ///
    /// * `f` - The function index.
    /// * `sizes` - The octet count of each local.
    ///
    /// # Returns
    ///
    /// The address of each local and the blocks, the same starts, or
    /// `StackFull`.
    fn take_blocks(&mut self, f: u32, sizes: &[u64]) -> Taken
    {
        let sp = self.mem.stack_top();
        let owner = self.frames.len() + 1;
        let mut made = Vec::with_capacity(sizes.len());
        for size in sizes
        {
            let Some(addr) = self.mem.push_stack(*size, owner)
            else
            {
                self.mem.pop_stack(&made, sp);
                return Err(TrapKind::StackFull { size: *size });
            };
            made.push(addr);
        }
        let owner = |slot| Owner::builder().func(f).slot(slot).build();
        do_for!((slot, a) in (0..).zip(&made), _ = self.owners.insert(*a, owner(slot)));
        Ok((made.clone(), made))
    }

    /// End the innermost call and give back its stack blocks; a result
    /// remains on the stack. A list or struct result is first copied to the
    /// caller's slot under it, unless it is built there, and the
    /// address of the slot remains.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap when there is no call.
    fn leave(&mut self) -> Step
    {
        ret_if!(self.park_at_end(), Ok(()));
        let frame = self.frames.pop().ok_or_else(|| malformed("no call"))?;
        let ret = self.module.funcs.get(frame.func as usize).and_then(|f| f.ret);
        do_if!(let Some(kind) = ret.filter(|k| k.is_aggregate()), self.dup_result(kind)?);
        self.mem.pop_stack(&frame.blocks, frame.sp);
        self.slots -= frame.locals.len();
        // The program has ended: C can call nothing more, so each leave ends;
        // then free each ring left, so no block remains held.
        ret_if!(!self.frames.is_empty() || !self.threads.on_main(), Ok(()));
        self.drop_thread_results()?;
        self.end_leaves()?;
        self.collect_rings()
    }

    /// Duplicate a list or struct result into the caller's slot, the address
    /// under it on the stack.
    ///
    /// # Arguments
    ///
    /// * `kind` - The result kind.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap either access hits.
    fn dup_result(&mut self, kind: DataKind) -> Step
    {
        let from = self.pop_ptr("ret")?;
        let to = self.stack.last().and_then(|v| v.as_ptr());
        let to = to.ok_or_else(|| malformed("ret needs the slot for the result"))?;
        ret_if!(from == to, Ok(()));
        self.mem.blit(to, from, kind)
    }

    /// Pop a value and write it.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap.
    fn print(&mut self) -> Step
    {
        let v = self.pop()?;
        write_line(&mut self.out, &text(v));
        Ok(())
    }

    /// Stop the run for a failure the program did not handle.
    ///
    /// # Arguments
    ///
    /// * `cause` - The reason the run stops.
    /// * `kind` - The kind of the value to show, when there is one; a list, a
    ///   struct or text comes as its address.
    ///
    /// # Returns
    ///
    /// The trap of `cause`, or the trap a read of the value meets.
    fn halt(&mut self, cause: HaltCause, kind: Option<DataKind>) -> Step
    {
        let shown = match kind
        {
            Some(k) if k.is_aggregate() =>
            {
                let addr = self.pop_ptr("halt")?;
                list_text(&self.mem, addr, k)?
            }
            Some(_) => text(self.pop()?),
            None => String::new(),
        };
        Err(match cause
        {
            HaltCause::NotGood => TrapKind::NotGood { text: shown },
            HaltCause::Assert => TrapKind::Assert { text: shown },
            HaltCause::NotFault => TrapKind::NotFault,
            HaltCause::NoData => TrapKind::NoData,
            HaltCause::NoRow => TrapKind::NoRow,
            HaltCause::WrongVariant => TrapKind::WrongVariant,
            HaltCause::StepNotPositive => TrapKind::StepNotPositive,
            HaltCause::ThreadsNotPositive => TrapKind::ThreadsNotPositive,
            HaltCause::ClosedHandle => TrapKind::ClosedHandle,
            HaltCause::NullFromC => TrapKind::NullFromC,
        })
    }

    /// Write a pooled text.
    ///
    /// # Arguments
    ///
    /// * `i` - The pool index.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap.
    fn print_text(&mut self, i: u32) -> Step
    {
        let texts = &self.module.texts;
        let line = texts.get(i as usize).ok_or_else(|| malformed("no text"))?;
        write_line(&mut self.out, line);
        Ok(())
    }

    /// Pop an address and push the value of a kind there.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind to read.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap the access hits.
    fn load(&mut self, kind: DataKind) -> Step
    {
        let addr = self.pop_ptr("load")?;
        let v = self.mem.load(addr, kind)?;
        self.push(v)
    }

    /// Pop an address, push the value of a kind at it and leave the default
    /// of the kind there, the zero word for an owner.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind; never a list or a struct, which moves through a
    ///   blit and a zero.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap the access hits.
    fn take(&mut self, kind: DataKind) -> Step
    {
        debug_assert!(
            !kind.is_aggregate(),
            "a list or struct moves through blit and zero"
        );
        let addr = self.pop_ptr("take")?;
        let v = self.mem.load(addr, kind)?;
        self.mem.store(addr, Value::default_of(kind))?;
        self.push(v)
    }

    /// Pop a value, then an address, and write the value there.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap the access hits.
    fn store(&mut self) -> Step
    {
        let v = self.pop()?;
        let addr = self.pop_ptr("store")?;
        self.mem.store(addr, v)
    }

    /// Write an argument into the slot of its parameter. A list or struct
    /// argument is the address of the value, and its octets are copied.
    ///
    /// # Arguments
    ///
    /// * `to` - The address of the parameter slot.
    /// * `v` - The argument.
    /// * `kind` - The kind of the parameter.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap the write hits.
    fn pass(&mut self, to: u64, v: Value, kind: DataKind) -> Step
    {
        ret_if!(!kind.is_aggregate(), self.mem.store(to, v));
        let from = v
            .as_ptr()
            .ok_or_else(|| malformed("a list or struct argument is an address"))?;
        self.mem.blit(to, from, kind)
    }

    /// Pop a cell number and push it counted from 0, or stop the program
    /// when it is outside the list.
    ///
    /// # Arguments
    ///
    /// * `len` - The number of cells.
    /// * `first` - The number of the first cell: 0 or 1.
    ///
    /// # Returns
    ///
    /// `Ok`, or `IndexOutOfRange`.
    fn index(&mut self, len: u32, first: u8) -> Step
    {
        let cell = self.pop_cell(u64::from(len), first)?;
        let usize = IntKind::new(false, Width::Platform);
        let platform = self.module.platform_bits;
        self.push(Value::int(usize, u128::from(cell), platform))
    }

    /// Pop a cell number and check it against a count of cells.
    ///
    /// # Arguments
    ///
    /// * `len` - The number of cells.
    /// * `first` - The number of the first cell: 0 or 1.
    ///
    /// # Returns
    ///
    /// The cell counted from 0, or `IndexOutOfRange`.
    fn pop_cell(&mut self, len: u64, first: u8) -> Result<u64, TrapKind>
    {
        let value = self.pop()?;
        cell_of(value, len, first)
    }

    /// Pop a length, a start, a source and the address of a slice slot, and
    /// make the slice of the cells from `start` on. A range past the end of
    /// a list or a slice traps; a range in a heap block must keep to the
    /// block, as a pointer step must.
    ///
    /// # Arguments
    ///
    /// * `stride` - The size of a cell.
    /// * `from` - What the source is.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap.
    fn make_slice(&mut self, stride: u32, from: SliceSource) -> Step
    {
        let len = self.pop_int("make_slice")?;
        let start = self.pop_int("make_slice")?;
        let source = self.pop_ptr("make_slice")?;
        let slot = self.pop_ptr("make_slice")?;
        let (len, start) = (
            u64::try_from(len).unwrap_or(u64::MAX),
            u64::try_from(start).unwrap_or(u64::MAX),
        );
        let (base, limit) = match from
        {
            SliceSource::Slice =>
            {
                slice_parts(&self.mem, source).map(|(b, c)| (b, Some(c)))?
            }
            SliceSource::List(n) => (source, Some(u64::from(n))),
            SliceSource::Checked | SliceSource::Block => (source, None),
        };
        let past = |limit| TrapKind::SliceOutOfRange { start, len, limit };
        let end = start.checked_add(len);
        do_if!(let Some(limit) = limit, ret_if!(end.is_none_or(|e| e > limit), Err(past(limit))));
        let stride = u64::from(stride);
        let first = self.wrap_addr(base.wrapping_add(start.wrapping_mul(stride)));
        let last = self.wrap_addr(first.wrapping_add(len.wrapping_mul(stride)));
        let block = from == SliceSource::Block;
        ret_if!(
            block && base == 0 && end != Some(0),
            Err(TrapKind::NullDeref { addr: base })
        );
        let inside =
            self.mem.steps_within(base, first) && self.mem.steps_within(base, last);
        ret_if!(block && !inside, Err(TrapKind::OutOfBounds { addr: last, size: 0 }));
        let word = u64::from(self.module.platform_bits / 8);
        let usize = IntKind::new(false, Width::Platform);
        self.mem.store(slot, Value::Ptr(first))?;
        let count = Value::int(usize, u128::from(len), self.module.platform_bits);
        self.mem.store(slot + word, count)?;
        self.push(Value::Ptr(slot))
    }

    /// Pop the address of a text slot, write a static text there with room
    /// 0, and push the address.
    ///
    /// # Arguments
    ///
    /// * `t` - The index of the text.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap.
    fn static_text(&mut self, t: u32) -> Step
    {
        let slot = self.pop_ptr("text")?;
        let at =
            self.texts.get(t as usize).copied().ok_or_else(|| malformed("no text"))?;
        let len = self.module.texts[t as usize].len() as u64;
        self.write_text(slot, at, len, 0)?;
        self.push(Value::Ptr(slot))
    }

    /// Pop the address of a plain list slot; point it at the static list of
    /// an index, with room 0, and push the address.
    ///
    /// # Arguments
    ///
    /// * `s` - The index of the static list.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap a write hits.
    fn static_seq(&mut self, s: u32) -> Step
    {
        let slot = self.pop_ptr("static_seq")?;
        let at = self.seqs.get(s as usize).copied();
        let at = at.ok_or_else(|| malformed("no static list"))?;
        let count = self.module.seqs[s as usize].cells.len() as u64;
        self.write_text(slot, at, count, 0)?;
        self.push(Value::Ptr(slot))
    }

    /// Pop the values of the pieces of a format, then the address of a text
    /// slot; write the text of each piece in a new heap block, keep it in
    /// the slot, and push the address.
    ///
    /// # Arguments
    ///
    /// * `f` - The index of the format.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap: `OutOfMem` when the heap has no room.
    fn format(&mut self, f: u32) -> Step
    {
        let args = self.module.formats.get(f as usize).cloned();
        let args = args.ok_or_else(|| malformed("no format"))?;
        let count = args.iter().filter(|a| matches!(a, FmtArg::Value(_))).count();
        let at = self.stack.len().checked_sub(count);
        let values =
            self.stack.split_off(at.ok_or_else(|| malformed("too few pieces"))?);
        let slot = self.pop_ptr("format")?;
        let mut values = values.into_iter();
        let mut out = String::new();
        for arg in args
        {
            let piece = match arg
            {
                FmtArg::Text(t) => self.module.texts.get(t as usize).cloned(),
                FmtArg::Value(kind) =>
                {
                    values.next().map(|v| self.piece_text(v, kind)).transpose()?
                }
            };
            out.push_str(&piece.ok_or_else(|| malformed("a piece is missing"))?);
        }
        let size = out.len() as u64;
        let block = self.mem.alloc(size, Origin::Heap, 0);
        let block = block.ok_or(TrapKind::OutOfMem { size })?;
        self.mem.fill_block(block, out.as_bytes())?;
        self.write_text(slot, block, size, size)?;
        self.push(Value::Ptr(slot))
    }

    /// The text a print writes for a piece of a format.
    ///
    /// # Arguments
    ///
    /// * `v` - The value, or the address of a list, a struct or text.
    /// * `kind` - Its kind.
    ///
    /// # Returns
    ///
    /// The text, or the trap a read hits.
    fn piece_text(&self, v: Value, kind: DataKind) -> Result<String, TrapKind>
    {
        shown_text(&self.mem, v, kind)
    }

    /// Pop the address of text and push the number of its characters.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap a read hits.
    fn char_count(&mut self) -> Step
    {
        let addr = self.pop_ptr("char_count")?;
        let count = text_at(&self.mem, addr)?.chars().count();
        let (usize, platform) =
            (IntKind::new(false, Width::Platform), self.module.platform_bits);
        self.push(Value::int(usize, count as u128, platform))
    }

    /// Pop a character number, then the address of text, and push the
    /// character at that number.
    ///
    /// # Arguments
    ///
    /// * `first` - The number of the first character: 0 or 1.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap for a number outside the text.
    fn char_at(&mut self, first: u8) -> Step
    {
        let index = self.pop()?;
        let addr = self.pop_ptr("char_at")?;
        let text = text_at(&self.mem, addr)?;
        let at = char_of(index, text.chars().count() as u64, first)?;
        let found =
            text.chars().nth(at as usize).ok_or_else(|| malformed("no character"))?;
        self.push(Value::Char(found))
    }

    /// Pop a u8 number, then the address of text, and push the character
    /// that starts at that u8, so a walk over the text reads each character
    /// once.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap for a number outside the text or inside a character.
    fn char_at_octet(&mut self) -> Step
    {
        let index = self.pop()?;
        let addr = self.pop_ptr("char_at_octet")?;
        let (base, count) = slice_parts(&self.mem, addr)?;
        let at = match index
        {
            Value::Int { raw, .. } => u64::try_from(raw).unwrap_or(u64::MAX),
            _ => return Err(malformed("a u8 number is an integer")),
        };
        let outside =
            TrapKind::CharOutOfRange { index: i128::from(at), first: 0, len: count };
        ret_if!(at >= count, Err(outside));
        let rest = self.mem.octets(base + at, (count - at).min(4))?;
        let text = String::from_utf8_lossy(&rest);
        let found = text.chars().next().filter(|c| *c != char::REPLACEMENT_CHARACTER);
        self.push(Value::Char(found.ok_or(outside)?))
    }

    /// The view of text on the stack, which remains there: its first u8 and
    /// its count.
    ///
    /// # Arguments
    ///
    /// * `op` - The name of the op, for the trap text.
    ///
    /// # Returns
    ///
    /// The address of the first u8 and the count, or a trap.
    fn top_view(&self, op: &str) -> Result<(u64, u64), TrapKind>
    {
        let addr = self.stack.last().and_then(|v| v.as_ptr());
        let addr = addr.ok_or_else(|| malformed(&format!("{op} needs a view")))?;
        slice_parts(&self.mem, addr)
    }

    /// Stop the program when the view of text on the stack starts or ends
    /// inside a character: the u8 at an edge continues a character.
    ///
    /// # Returns
    ///
    /// `Ok`, or `TextCut`.
    fn text_edges(&mut self) -> Step
    {
        let (base, count) = self.top_view("text_edges")?;
        ret_if!(base == 0 && count == 0, Ok(()));
        let cut = [base, base + count]
            .into_iter()
            .find(|at| self.mem.octet_at(*at).is_some_and(|b| b & 0xC0 == 0x80));
        cut.map_or(Ok(()), |addr| Err(TrapKind::TextCut { addr }))
    }

    /// Stop the program when the u8s of the plain list on the stack are not
    /// UTF-8.
    ///
    /// # Returns
    ///
    /// `Ok`, or `BadUtf8` at the first u8 that is not.
    fn check_utf8(&mut self) -> Step
    {
        let (base, count) = self.top_view("check_utf8")?;
        let raw = self.mem.octets(base, count)?;
        std::str::from_utf8(&raw)
            .map(drop)
            .map_err(|e| TrapKind::BadUtf8 { addr: base + e.valid_up_to() as u64 })
    }

    /// Write the three words of a text.
    ///
    /// # Arguments
    ///
    /// * `slot` - The address of the text.
    /// * `at` - The address of its u8s.
    /// * `len` - Their count.
    /// * `room` - The size of its heap block; 0 for static text.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap a write hits.
    fn write_text(&mut self, slot: u64, at: u64, len: u64, room: u64) -> Step
    {
        let platform = self.module.platform_bits;
        let word = u64::from(platform / 8);
        let usize = IntKind::new(false, Width::Platform);
        self.mem.store(slot, Value::Ptr(at))?;
        self.mem.store(slot + word, Value::int(usize, u128::from(len), platform))?;
        self.mem.store(slot + 2 * word, Value::int(usize, u128::from(room), platform))
    }

    /// The address and the kind of each text and each plain list in a value:
    /// the value itself for one of these, and each field or cell of one, at
    /// each depth, for a struct or a counted list. The cells of a plain list
    /// sit in its block, so the walk leaves them out.
    ///
    /// # Arguments
    ///
    /// * `addr` - The address of the value.
    /// * `kind` - Its kind.
    ///
    /// # Returns
    ///
    /// The addresses with their kinds, in storage order.
    fn blocks_in(&self, addr: u64, kind: DataKind) -> Vec<(u64, DataKind)>
    {
        let kind = kind.repr();
        let platform = self.module.platform_bits;
        if let Some(s) = kind.as_struct()
        {
            let fields =
                s.fields().iter().enumerate().filter(|(_, (_, k))| k.holds_text());
            let at = |(i, (_, k)): (usize, &(String, DataKind))| {
                self.blocks_in(addr + u64::from(s.offset(i, platform)), *k)
            };
            return fields.flat_map(at).collect();
        }
        if let Some(l) = kind.as_list().filter(|l| l.cell.holds_text())
        {
            let stride = u64::from(l.cell.size(platform));
            let cells = 0..u64::from(l.len);
            return cells
                .flat_map(|i| self.blocks_in(addr + i * stride, l.cell))
                .collect();
        }
        let held = kind.is_text() || kind.is_seq() || kind.is_fn();
        tern!(held, vec![(addr, kind)], Vec::new())
    }

    /// The room of the text or the list at an address: the size of its heap
    /// block, or 0 when it owns none.
    ///
    /// # Arguments
    ///
    /// * `addr` - The address of the text or the list.
    ///
    /// # Returns
    ///
    /// The room, or the trap the read hits.
    fn room_of(&self, addr: u64) -> Result<u64, TrapKind>
    {
        let word = u64::from(self.module.platform_bits / 8);
        let room = self.mem.load(addr + 2 * word, DataKind::USIZE)?;
        Ok(tern!(let Value::Int { raw, .. } = room, raw as u64, 0))
    }

    /// The size of one cell of text or of a plain list.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind of the text or the list.
    ///
    /// # Returns
    ///
    /// The size in octets.
    fn stride_of(&self, kind: DataKind) -> u64
    {
        let platform = self.module.platform_bits;
        kind.as_seq().map_or(1, |s| u64::from(s.cell.size(platform)))
    }

    /// Free each text and plain list in a value and leave each blank: one with
    /// room 0 owns no block, so its cells remain. A list that owns its block
    /// drops each of its cells first.
    ///
    /// # Arguments
    ///
    /// * `addr` - The address of the value.
    /// * `kind` - Its kind.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap a read or the free hits.
    fn drop_value(&mut self, addr: u64, kind: DataKind) -> Step
    {
        for (at, k) in self.blocks_in(addr, kind)
        {
            do_if!(k.is_fn(), {
                self.drop_fn(at)?;
                continue;
            });
            let (base, count) = slice_parts(&self.mem, at)?;
            // A block other values still hold remains; the last one frees it.
            // One still held can be part of a ring, so the collector notes it.
            let owned = self.room_of(at)? > 0;
            let last = owned && self.mem.release(base)?;
            // A block let go is queued, so a long chain frees in a loop, not
            // in one call for each link.
            do_if!(last, self.freeing.push((base, count, k)));
            do_if!(owned && !last, self.note_candidate(base)?);
            self.mem.zero(at, k)?;
        }
        ret_if!(self.draining, Ok(()));
        self.draining = true;
        let drained = self.drain_frees();
        self.draining = false;
        drained
    }

    /// Free each queued block, dropping its cells first; a cell let go joins
    /// the queue.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap a read or a free hits.
    fn drain_frees(&mut self) -> Step
    {
        while let Some((base, count, k)) = self.freeing.pop()
        {
            self.drop_cells(base, count, k)?;
            self.mem.free(base)?;
        }
        Ok(())
    }

    /// Drop each cell of a plain list that holds text or a list.
    ///
    /// # Arguments
    ///
    /// * `base` - The address of the first cell.
    /// * `count` - The number of cells.
    /// * `kind` - The kind of the text or the list.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap a drop hits.
    fn drop_cells(&mut self, base: u64, count: u64, kind: DataKind) -> Step
    {
        let Some(cell) = kind.as_seq().map(|s| s.cell).filter(|c| c.holds_text())
        else
        {
            return Ok(());
        };
        let stride = self.stride_of(kind);
        do_for!(i in 0..count, self.drop_value(base + i * stride, cell)?);
        Ok(())
    }

    /// Give the text or the list at an address a new heap block with the
    /// same cells, each text and list in the cells duplicated in turn. One
    /// with no cells keeps no block.
    ///
    /// # Arguments
    ///
    /// * `at` - The address of the text or the list.
    /// * `kind` - Its kind.
    ///
    /// # Returns
    ///
    /// `Ok`, a trap a read hits, or `OutOfMem`.
    fn clone_block(&mut self, at: u64, kind: DataKind) -> Step
    {
        let (base, count) = slice_parts(&self.mem, at)?;
        let stride = self.stride_of(kind);
        let size = count * stride;
        ret_if!(size == 0, self.write_text(at, 0, 0, 0));
        let content = self.mem.octets(base, size)?;
        let block = self.mem.alloc(size, Origin::Heap, 0);
        let block = block.ok_or(TrapKind::OutOfMem { size })?;
        do_if!(let Some(s) = kind.as_seq(), self.mem.set_kind(block, s.cell));
        self.mem.fill_block(block, &content)?;
        self.write_text(at, block, count, size)?;
        let cell = kind.as_seq().map(|s| s.cell).filter(|c| c.holds_text());
        do_if!(let Some(cell) = cell, do_for!(i in 0..count, self.dup_value(block + i * stride, cell)?));
        Ok(())
    }

    /// Give each text and list in a value whose cells sit outside static
    /// storage a new heap block with the same cells, so the value no longer
    /// shares them with the one it was copied from: one that owns a heap
    /// block, and one a caller lent with a room of 0. Static text is shared,
    /// since nothing writes it.
    ///
    /// # Arguments
    ///
    /// * `addr` - The address of the value.
    /// * `kind` - Its kind.
    ///
    /// # Returns
    ///
    /// `Ok`, a trap a read hits, or `OutOfMem`.
    fn dup_value(&mut self, addr: u64, kind: DataKind) -> Step
    {
        for (at, k) in self.blocks_in(addr, kind)
        {
            do_if!(k.is_fn(), {
                self.dup_fn(at)?;
                continue;
            });
            let base = self.mem.load(at, DataKind::OPAQUE)?.as_ptr().unwrap_or(0);
            do_if!(base == 0 || self.mem.is_frozen(base), continue);
            // An owned block is shared and counted; a lent one (room 0) holds
            // no count to share, and a pinned one is never shared, so each is
            // copied.
            let pinned = self.mem.live_block(base).is_some_and(|b| b.pinned);
            if self.room_of(at)? > 0 && !pinned
            {
                self.mem.retain(base)?;
                continue;
            }
            self.clone_block(at, k)?;
        }
        Ok(())
    }

    /// Give each text and list in a value that owns no block so far a block of
    /// its own: one with cells and a room of 0 gets a new heap block with the
    /// same cells.
    ///
    /// # Arguments
    ///
    /// * `addr` - The address of the value.
    /// * `kind` - Its kind.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap the allocation or a write hits.
    fn own_value(&mut self, addr: u64, kind: DataKind) -> Step
    {
        for (at, k) in self.blocks_in(addr, kind)
        {
            do_if!(k.is_fn(), continue);
            if self.room_of(at)? == 0
            {
                self.clone_block(at, k)?;
                continue;
            }
            self.unshare(at, k)?;
        }
        Ok(())
    }

    /// Give the text or the list at an address a block of its own when other
    /// values share its block, so a write reaches this value alone.
    ///
    /// # Arguments
    ///
    /// * `at` - The address of the text or the list, which owns its block.
    /// * `kind` - Its kind.
    ///
    /// # Returns
    ///
    /// `Ok`, a trap a read hits, or `OutOfMem`.
    fn unshare(&mut self, at: u64, kind: DataKind) -> Step
    {
        let (base, _) = slice_parts(&self.mem, at)?;
        ret_if!(base == 0 || self.mem.count(base) <= 1, Ok(()));
        self.clone_block(at, kind)?;
        // The other holders keep the old block, so this release never frees.
        self.mem.release(base)?;
        Ok(())
    }

    /// Pop the address of a counted list, then the address of a slot; move the
    /// cells to a new heap block and write the plain list of them in the slot.
    ///
    /// # Arguments
    ///
    /// * `kind` - The counted list kind.
    ///
    /// # Returns
    ///
    /// `Ok`, a trap a read hits, or `OutOfMem`.
    fn clone_to_heap(&mut self, kind: DataKind) -> Step
    {
        let src = self.pop_ptr("to_heap")?;
        let dst = self.pop_ptr("to_heap")?;
        let platform = self.module.platform_bits;
        let list =
            kind.as_list().ok_or_else(|| malformed("to_heap takes a counted list"))?;
        let count = u64::from(list.len);
        let size = count * u64::from(list.cell.size(platform));
        ret_if!(size == 0, self.write_text(dst, 0, 0, 0));
        let content = self.mem.octets(src, size)?;
        let block = self.mem.alloc(size, Origin::Heap, 0);
        let block = block.ok_or(TrapKind::OutOfMem { size })?;
        self.mem.set_kind(block, list.cell);
        self.mem.fill_block(block, &content)?;
        self.write_text(dst, block, count, size)
    }

    /// Pop the address of a value, then the address of a plain list;
    /// move the value into a new last cell of the list and leave the default
    /// of the cell kind in its place. A list with a room of 0 takes a block of
    /// its own first, and a full block moves to one twice its size, four
    /// cells at the least.
    ///
    /// # Arguments
    ///
    /// * `kind` - The list kind.
    ///
    /// # Returns
    ///
    /// `Ok`, a trap a read hits, or `OutOfMem`.
    fn add_cell(&mut self, kind: DataKind) -> Step
    {
        let src = self.pop_ptr("add_cell")?;
        let at = self.pop_ptr("add_cell")?;
        let (_, count) = slice_parts(&self.mem, at)?;
        self.put_cell(at, kind, src, count)
    }

    /// Give a plain list a block of its own with room for one more cell, move
    /// the cells from a number on one cell on, and move a value into the cell
    /// at that number, leaving the default of the cell kind in its place.
    ///
    /// # Arguments
    ///
    /// * `at` - The address of the list.
    /// * `kind` - The list kind.
    /// * `src` - The address of the new cell.
    /// * `n` - The number of the new cell from 0, at most the count.
    ///
    /// # Returns
    ///
    /// `Ok`, a trap a read hits, or `OutOfMem`.
    fn put_cell(&mut self, at: u64, kind: DataKind, src: u64, n: u64) -> Step
    {
        let cell =
            kind.as_seq().ok_or_else(|| malformed("add_cell takes a list"))?.cell;
        let stride = self.stride_of(kind);
        self.own_value(at, kind)?;
        let (base, count) = slice_parts(&self.mem, at)?;
        let held = self.room_of(at)?;
        let need = (count + 1).saturating_mul(stride);
        let (mut block, mut room) = (base, held);
        if need > held
        {
            room = need.max(held.saturating_mul(2)).max(4 * stride);
            // A list with a room of 0 owns no block to move.
            block = self.mem.realloc(tern!(held == 0, 0, base), room)?;
            self.mem.set_kind(block, cell);
        }
        for i in (n..count).rev()
        {
            self.mem.blit(block + (i + 1) * stride, block + i * stride, cell)?;
        }
        self.mem.blit(block + n * stride, src, cell)?;
        self.mem.zero(src, cell)?;
        self.write_text(at, block, count + 1, room)
    }

    /// Pop a character, a character number and the address of text, and put
    /// the character in place of that one. The text takes a block of its own
    /// first when its room is 0.
    ///
    /// # Arguments
    ///
    /// * `first` - The number of the first character: 0 or 1.
    ///
    /// # Returns
    ///
    /// `Ok`, `CharOutOfRange` for a number outside the text, or a trap a read
    /// or the allocation hits.
    fn set_char(&mut self, first: u8) -> Step
    {
        let value = self.pop()?;
        let ch = tern!(let Value::Char(c) = value, c, return Err(malformed("set_char takes a character")));
        let index = self.pop()?;
        let at = self.pop_ptr("set_char")?;
        let text = text_at(&self.mem, at)?;
        let n = char_of(index, text.chars().count() as u64, first)?;
        let swap = |(i, c): (usize, char)| tern!(i as u64 == n, ch, c);
        let edited: String = text.chars().enumerate().map(swap).collect();
        self.own_value(at, DataKind::TEXT)?;
        self.put_text(at, edited.as_bytes())
    }

    /// Pop a value of a kind, a character or the address of text or a view of
    /// text, then the address of text, and add the u8s of the value at the
    /// end of the text. The text takes a block of its own first when its room
    /// is 0.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind of the value.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap a read or the allocation hits.
    fn add_text(&mut self, kind: DataKind) -> Step
    {
        let value = self.pop()?;
        let at = self.pop_ptr("add_text")?;
        let added = self.octets_of(value, kind)?;
        self.own_value(at, DataKind::TEXT)?;
        let (base, count) = slice_parts(&self.mem, at)?;
        let mut text = self.mem.octets(base, count)?;
        text.extend(added);
        self.put_text(at, &text)
    }

    /// The u8s of a value an add puts in text: a character, or the address of
    /// text or a view of text.
    ///
    /// # Arguments
    ///
    /// * `value` - The value.
    /// * `kind` - Its kind.
    ///
    /// # Returns
    ///
    /// The u8s, or a trap a read hits.
    fn octets_of(&self, value: Value, kind: DataKind) -> Result<Vec<u8>, TrapKind>
    {
        ret_if!(let Value::Char(c) = value, Ok(c.to_string().into_bytes()));
        let from = value.as_ptr().filter(|_| kind.is_text());
        let from =
            from.ok_or_else(|| malformed("add_text takes text or a character"))?;
        let (base, count) = slice_parts(&self.mem, from)?;
        self.mem.octets(base, count)
    }

    /// Pop a value of a kind, a character or the address of text or a view of
    /// text, then a character number, then the address of text, and put the
    /// u8s of the value in front of that character. A number equal to the
    /// character count puts them at the end. The text takes a block of its
    /// own first when its room is 0.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind of the value.
    /// * `first` - The number of the first character: 0 or 1.
    ///
    /// # Returns
    ///
    /// `Ok`, `NoPlaceToInsert` for a number past the count, or a trap a read
    /// or the allocation hits.
    fn insert_text(&mut self, kind: DataKind, first: u8) -> Step
    {
        let value = self.pop()?;
        let added = self.octets_of(value, kind)?;
        let index = self.pop()?;
        let at = self.pop_ptr("insert_text")?;
        let text = text_at(&self.mem, at)?;
        let n = place_of(index, text.chars().count() as u64, first)?;
        let split = text.char_indices().nth(n as usize).map_or(text.len(), |(i, _)| i);
        let mut edited = text.into_bytes();
        edited.splice(split..split, added);
        self.own_value(at, DataKind::TEXT)?;
        self.put_text(at, &edited)
    }

    /// Pop a value of a kind, a character or the address of text or a view of
    /// text, then the last and the first number of a range, then the address
    /// of text, and put the u8s of the value in place of the range, both ends
    /// included. The text takes a block of its own first when its room is 0.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind of the value.
    /// * `chars` - Whether the numbers count characters from 1, not u8 cells
    ///   from 0.
    ///
    /// # Returns
    ///
    /// `Ok`, `IndexOutOfRange` or `CharOutOfRange` for a number outside the
    /// text, `EndBeforeStart`, `TextCut` for an edge inside a character, or a
    /// trap a read or the allocation hits.
    fn replace_text(&mut self, kind: DataKind, chars: bool) -> Step
    {
        let value = self.pop()?;
        let added = self.octets_of(value, kind)?;
        let end = self.pop()?;
        let start = self.pop()?;
        let at = self.pop_ptr("replace_text")?;
        let text = text_at(&self.mem, at)?;
        let (from, to) = tern!(
            chars,
            char_span(&text, start, end)?,
            self.cell_span(at, &text, start, end)?
        );
        let mut edited = text.into_bytes();
        edited.splice(from..to, added);
        self.own_value(at, DataKind::TEXT)?;
        self.put_text(at, &edited)
    }

    /// The u8 offsets of a range of u8 cells of text, counted from 0, both
    /// ends included.
    ///
    /// # Arguments
    ///
    /// * `at` - The address of the text.
    /// * `text` - Its characters.
    /// * `start` - The first cell.
    /// * `end` - The last cell.
    ///
    /// # Returns
    ///
    /// The start and the end past the last cell, or `IndexOutOfRange`,
    /// `EndBeforeStart`, or `TextCut` at an edge inside a character.
    fn cell_span(
        &self, at: u64, text: &str, start: Value, end: Value,
    ) -> Result<(usize, usize), TrapKind>
    {
        let len = text.len() as u64;
        let (lo, hi) = (cell_of(start, len, 0)?, cell_of(end, len, 0)?);
        in_order(lo, hi, 0)?;
        let (base, _) = slice_parts(&self.mem, at)?;
        let cut =
            [lo, hi + 1].into_iter().find(|n| !text.is_char_boundary(*n as usize));
        ret_if!(let Some(n) = cut, Err(TrapKind::TextCut { addr: base + n }));
        Ok((lo as usize, hi as usize + 1))
    }

    /// Pop the address of a new cell, a cell number and the address of a
    /// plain list, and move the cell in front of the cell at that number; the
    /// cells from there on move one cell on. A number equal to the count puts
    /// the cell at the end. The list takes a block of its own first.
    ///
    /// # Arguments
    ///
    /// * `kind` - The list kind.
    /// * `first` - The number of the first cell: 0 or 1.
    ///
    /// # Returns
    ///
    /// `Ok`, `NoPlaceToInsert` for a number past the count, a trap a read
    /// hits, or `OutOfMem`.
    fn insert_cell(&mut self, kind: DataKind, first: u8) -> Step
    {
        let src = self.pop_ptr("insert_cell")?;
        let index = self.pop()?;
        let at = self.pop_ptr("insert_cell")?;
        let (_, count) = slice_parts(&self.mem, at)?;
        let n = place_of(index, count, first)?;
        self.put_cell(at, kind, src, n)
    }

    /// Write u8s as the whole text at an address: in the block of the text
    /// when the block holds them all, else in a new block twice its size, 16
    /// u8s at the least. The text owns its block or has a room of 0.
    ///
    /// # Arguments
    ///
    /// * `at` - The address of the text.
    /// * `octets` - The u8s of the new text.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap a write or the allocation hits.
    fn put_text(&mut self, at: u64, octets: &[u8]) -> Step
    {
        let (base, _) = slice_parts(&self.mem, at)?;
        let held = self.room_of(at)?;
        let len = octets.len() as u64;
        let (mut block, mut room) = (base, held);
        if len > held
        {
            room = len.max(held.saturating_mul(2)).max(16);
            // Text with a room of 0 owns no block to move.
            block = self.mem.realloc(tern!(held == 0, 0, base), room)?;
        }
        self.mem.write_octets(block, octets)?;
        self.write_text(at, block, len, room)
    }

    /// Remove the last cell of a plain list: drop it when the list
    /// owns its block, and take one from the count. A list with a room of 0
    /// reads cells it shares, so those cells remain unchanged.
    ///
    /// # Arguments
    ///
    /// * `at` - The address of the list.
    /// * `kind` - The list kind.
    ///
    /// # Returns
    ///
    /// `Ok`, `NoCellToRemove` for a list with no cells, or a trap a read or a
    /// drop hits.
    fn remove_cell(&mut self, at: u64, kind: DataKind) -> Step
    {
        ret_if!(kind.is_text(), self.remove_char(at));
        let cell =
            kind.as_seq().ok_or_else(|| malformed("remove_cell takes a list"))?.cell;
        let (_, count) = slice_parts(&self.mem, at)?;
        ret_if!(count == 0, Err(TrapKind::NoCellToRemove));
        // The drop writes into the block, so a shared one is copied first.
        do_if!(self.room_of(at)? > 0, self.unshare(at, kind)?);
        let room = self.room_of(at)?;
        let (base, _) = slice_parts(&self.mem, at)?;
        let last = base + (count - 1) * self.stride_of(kind);
        do_if!(room > 0, self.drop_value(last, cell)?);
        self.write_text(at, base, count - 1, room)
    }

    /// Remove the last character of text: take its u8s off the count. Text
    /// with a room of 0 reads u8s it shares, so those remain unchanged.
    ///
    /// # Arguments
    ///
    /// * `at` - The address of the text.
    ///
    /// # Returns
    ///
    /// `Ok`, `NoCharToRemove` for text with no characters, or a trap a read
    /// hits.
    fn remove_char(&mut self, at: u64) -> Step
    {
        let text = text_at(&self.mem, at)?;
        let Some((last, _)) = text.char_indices().next_back()
        else
        {
            return Err(TrapKind::NoCharToRemove);
        };
        let (base, _) = slice_parts(&self.mem, at)?;
        let room = self.room_of(at)?;
        self.write_text(at, base, last as u64, room)
    }

    /// Pop the addresses of two plain lists, the right one first, and
    /// push whether the two hold equal cells.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind of the left list.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap a read hits.
    fn seq_eq(&mut self, kind: DataKind) -> Step
    {
        let r = self.pop_ptr("seq_eq")?;
        let l = self.pop_ptr("seq_eq")?;
        let same = self.cells_equal(l, r, kind)?;
        self.push(Value::Bool(same))
    }

    /// Lend each text in a value to a parameter for one call: give it a room
    /// of 0, so it reads the caller's u8s and a drop of it frees nothing.
    ///
    /// # Arguments
    ///
    /// * `addr` - The address of the value.
    /// * `kind` - Its kind.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap the write hits.
    fn lend_value(&mut self, addr: u64, kind: DataKind) -> Step
    {
        let platform = self.module.platform_bits;
        let word = u64::from(platform / 8);
        let zero = Value::int(IntKind::new(false, Width::Platform), 0, platform);
        for (at, k) in self.blocks_in(addr, kind)
        {
            do_if!(k.is_fn(), {
                self.lend_fn(at)?;
                continue;
            });
            self.mem.store(at + 2 * word, zero)?;
        }
        Ok(())
    }

    /// Pop a cell number, then the address of a slice, and push the address
    /// of that cell; a number outside the slice traps.
    ///
    /// # Arguments
    ///
    /// * `stride` - The size of a cell.
    /// * `first` - The number of the first cell: 0 or 1.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap.
    fn slice_cell(&mut self, stride: u32, first: u8) -> Step
    {
        let index = self.pop()?;
        let slice = self.pop_ptr("slice_cell")?;
        let (base, count) = slice_parts(&self.mem, slice)?;
        self.push(index)?;
        let cell = self.pop_cell(count, first)?;
        let to = base.wrapping_add(cell.wrapping_mul(u64::from(stride)));
        self.push(Value::Ptr(self.wrap_addr(to)))
    }

    /// Pop a cell number and the address of the box of an object, and push
    /// the address of its fields; stop the program when the box holds no
    /// object.
    ///
    /// # Arguments
    ///
    /// * `stride` - The size of the fields.
    ///
    /// # Returns
    ///
    /// `Ok`, or `NullObject`.
    fn object_cell(&mut self, stride: u32) -> Step
    {
        let index = self.pop()?;
        let object = self.pop_ptr("object_cell")?;
        let (base, count) = slice_parts(&self.mem, object)?;
        ret_if!(count == 0, Err(TrapKind::NullObject));
        self.push(index)?;
        let cell = self.pop_cell(count, 0)?;
        let to = base.wrapping_add(cell.wrapping_mul(u64::from(stride)));
        self.push(Value::Ptr(self.wrap_addr(to)))
    }

    /// Pop a source address and a destination address, and duplicate a value
    /// of a kind from one to the other.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind of the value, such as a list.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap either access hits.
    fn blit(&mut self, kind: DataKind) -> Step
    {
        let from = self.pop_ptr("blit")?;
        let to = self.pop_ptr("blit")?;
        self.mem.blit(to, from, kind)
    }

    /// Pop the addresses of two texts or views of text and push whether the two
    /// hold the same u8s.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap a read hits.
    fn text_eq(&mut self) -> Step
    {
        let r = self.pop_ptr("text_eq")?;
        let l = self.pop_ptr("text_eq")?;
        let octets = |at: u64| {
            let (base, count) = slice_parts(&self.mem, at)?;
            self.mem.octets(base, count)
        };
        let same = octets(l)? == octets(r)?;
        self.push(Value::Bool(same))
    }

    /// Pop the addresses of two lists and push whether their cells are
    /// equal, one cell at a time.
    ///
    /// # Arguments
    ///
    /// * `kind` - The list kind.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap a read of a cell hits.
    fn list_eq(&mut self, kind: DataKind) -> Step
    {
        let r = self.pop_ptr("list_eq")?;
        let l = self.pop_ptr("list_eq")?;
        let same = self.cells_equal(l, r, kind)?;
        self.push(Value::Bool(same))
    }

    /// Whether the values of a kind at two addresses are equal; for a list,
    /// whether each cell equals the cell at the same place, and for a struct,
    /// whether each field equals the same field of the other. The walk keeps
    /// the pairs still to compare in a list of its own, so a long chain of
    /// objects takes no stack; two objects met before count as equal, so a
    /// ring ends.
    ///
    /// # Arguments
    ///
    /// * `l` - The first address.
    /// * `r` - The second address.
    /// * `kind` - The kind.
    ///
    /// # Returns
    ///
    /// Whether the two are equal, or the trap a read hits.
    fn cells_equal(&mut self, l: u64, r: u64, kind: DataKind)
    -> Result<bool, TrapKind>
    {
        let mut work = vec![(l, r, kind)];
        let mut seen = HashSet::new();
        while let Some((l, r, kind)) = work.pop()
        {
            ret_if!(!self.equal_step(l, r, kind, &mut work, &mut seen)?, Ok(false));
        }
        Ok(true)
    }

    /// Compare one pair of values: scalars and text at once, and the parts of
    /// a list, a plain list, an object or a struct through adding them to the
    /// work list.
    ///
    /// # Arguments
    ///
    /// * `l` - The first address.
    /// * `r` - The second address.
    /// * `kind` - The kind.
    /// * `work` - The pairs still to compare, added to.
    /// * `seen` - The pairs of objects met so far, added to.
    ///
    /// # Returns
    ///
    /// `false` when the pair differs, else `true`, or the trap a read hits.
    fn equal_step(
        &self, l: u64, r: u64, kind: DataKind, work: &mut Vec<(u64, u64, DataKind)>,
        seen: &mut HashSet<(u64, u64)>,
    ) -> Result<bool, TrapKind>
    {
        let kind = kind.repr();
        let platform = self.module.platform_bits;
        ret_if!(kind.is_trait_value(), self.held_equal(l, r, kind, work));
        ret_if!(kind.is_text(), Ok(text_at(&self.mem, l)? == text_at(&self.mem, r)?));
        ret_if!(kind.is_table(), self.table_equal(l, r, kind, work));
        if let Some(seq) = kind.as_seq()
        {
            let ((lb, lc), (rb, rc)) =
                (slice_parts(&self.mem, l)?, slice_parts(&self.mem, r)?);
            ret_if!(lc != rc, Ok(false));
            // An object is equal to itself at once, and one pair is compared
            // once.
            ret_if!(seq.boxed && (lb == rb || !seen.insert((lb, rb))), Ok(true));
            let stride = self.stride_of(kind);
            work.extend((0..lc).map(|i| (lb + i * stride, rb + i * stride, seq.cell)));
            return Ok(true);
        }
        if let Some(s) = kind.as_struct()
        {
            let fields = s.fields().iter().enumerate();
            let at = |i: usize| u64::from(s.offset(i, platform));
            work.extend(fields.map(|(i, (_, k))| (l + at(i), r + at(i), *k)));
            return Ok(true);
        }
        let Some(list) = kind.as_list()
        else
        {
            let (a, b) = (self.mem.load(l, kind)?, self.mem.load(r, kind)?);
            return compare(CmpOp::Eq, a, b).map_err(eval_trap);
        };
        let stride = u64::from(list.cell.size(platform));
        work.extend(
            (0..u64::from(list.len))
                .map(|i| (l + i * stride, r + i * stride, list.cell)),
        );
        Ok(true)
    }

    /// Compare two trait values through the values held inside: values of two
    /// data kinds differ, and the held values of one data kind join the
    /// pairs to compare.
    ///
    /// # Arguments
    ///
    /// * `l` - The address of the first trait value.
    /// * `r` - The address of the second.
    /// * `kind` - The trait value kind.
    /// * `work` - The pairs still to compare, added to.
    ///
    /// # Returns
    ///
    /// `false` when the pair differs, else `true`, or the trap a read hits.
    fn held_equal(
        &self, l: u64, r: u64, kind: DataKind, work: &mut Vec<(u64, u64, DataKind)>,
    ) -> Result<bool, TrapKind>
    {
        let word =
            |at: u64| self.mem.load(at, kind).map(|v| v.as_ptr().unwrap_or(0) & !1);
        let (lw, rw) = (word(l)?, word(r)?);
        ret_if!(lw == rw, Ok(true));
        let (Some((lr, lk)), Some((rr, rk))) =
            (self.record_of(lw)?, self.record_of(rw)?)
        else
        {
            return Ok(false);
        };
        ret_if!(lk != rk, Ok(false));
        let shape = lk.as_struct().ok_or_else(|| malformed("a closure record"))?;
        let (at, held) =
            shape.field(HELD_FIELD).ok_or_else(|| malformed("a held value"))?;
        let offset = u64::from(shape.offset(at, self.module.platform_bits));
        work.push((lr + offset, rr + offset, held));
        Ok(true)
    }

    /// Pop an element offset and an address, and push the address moved
    /// `offset` elements, wrapped at the platform width. A step off
    /// null traps as a null access: no offset turns null into the address
    /// of a block, whatever number it adds. A step from an address in a
    /// block must land in that block, one past its end included, or it
    /// traps as out of bounds with no octets, since the step accesses
    /// nothing: no offset leads from one block into another.
    ///
    /// # Arguments
    ///
    /// * `stride` - The element size.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap.
    fn ptr_add(&mut self, stride: u32) -> Step
    {
        let offset = self.pop_int("ptr_add")? as i128;
        let addr = self.pop_ptr("ptr_add")?;
        ret_if!(addr == 0 && offset != 0, Err(TrapKind::NullDeref { addr }));
        let moved = offset.wrapping_mul(i128::from(stride)) as u64;
        let to = self.wrap_addr(addr.wrapping_add(moved));
        let outside = TrapKind::OutOfBounds { addr: to, size: 0 };
        ret_if!(!self.mem.steps_within(addr, to), Err(outside));
        self.push(Value::Ptr(to))
    }

    /// Pop two addresses in one block and push their distance in elements,
    /// an `isize`.
    ///
    /// # Arguments
    ///
    /// * `stride` - The element size.
    ///
    /// # Returns
    ///
    /// `Ok`, or `MixedBlocks` when no live block reaches both.
    fn ptr_sub(&mut self, stride: u32) -> Step
    {
        ret_if!(stride == 0, Err(malformed("ptr_sub needs a stride")));
        let r = self.pop_ptr("ptr_sub")?;
        let l = self.pop_ptr("ptr_sub")?;
        ret_if!(!self.mem.same_block(l, r), Err(TrapKind::MixedBlocks));
        let distance = (i128::from(l) - i128::from(r)) / i128::from(stride);
        self.push(Value::int(ISIZE, distance as u128, self.module.platform_bits))
    }

    /// Pop an element count and push the start of a new heap block that
    /// holds `count` elements, or null when the heap has no room or the
    /// octet count overflows.
    ///
    /// # Arguments
    ///
    /// * `stride` - The element size.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap.
    fn alloc(&mut self, stride: u32) -> Step
    {
        let count = self.pop_int("alloc")?;
        let size = count.checked_mul(u128::from(stride));
        let size = size.and_then(|s| u64::try_from(s).ok());
        let addr = size.and_then(|s| self.mem.alloc(s, Origin::Heap, 0));
        self.push(addr.map_or(Value::NULL, Value::Ptr))
    }

    /// Pop an element count and the start of a heap block, and push the
    /// start of the block resized to `count` elements.
    ///
    /// # Arguments
    ///
    /// * `stride` - The element size.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap: `OutOfMem` when the heap has no room or the octet
    /// count overflows, `BadFree` or `DoubleFree` for an address that is
    /// not the start of a live heap block.
    fn realloc(&mut self, stride: u32) -> Step
    {
        let count = self.pop_int("realloc")?;
        let addr = self.pop_ptr("realloc")?;
        let wide = count.saturating_mul(u128::from(stride));
        let full = TrapKind::OutOfMem { size: u64::MAX };
        let size = u64::try_from(wide).map_err(|_| full)?;
        let moved = self.mem.realloc(addr, size)?;
        self.push(Value::Ptr(moved))
    }

    /// Pop a destination address, a cell count and a source address, and
    /// write the cells from the source to the destination. A count of 0
    /// touches nothing.
    ///
    /// # Arguments
    ///
    /// * `stride` - The cell size.
    /// * `overlap` - Whether the two ranges can overlap.
    ///
    /// # Returns
    ///
    /// `Ok`, a trap either range hits, or `Overlap` when the ranges overlap
    /// and must not.
    fn mem_blit(&mut self, stride: u32, overlap: bool) -> Step
    {
        let dst = self.pop_ptr("mem_blit")?;
        let count = self.pop_int("mem_blit")?;
        let src = self.pop_ptr("mem_blit")?;
        let len = octet_count(count, u64::from(stride), dst)?;
        ret_if!(len == 0, Ok(()));
        let raw = self.mem.octets(src, len)?;
        let apart = src.saturating_add(len) <= dst || dst.saturating_add(len) <= src;
        ret_if!(!overlap && !apart, Err(TrapKind::Overlap { addr: dst }));
        self.mem.write_octets(dst, &raw)
    }

    /// Pop a cell count, a value and an address, and write the value to
    /// each cell from the address on. A count of 0 touches nothing.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind of each cell.
    ///
    /// # Returns
    ///
    /// `Ok`, or the trap a write hits.
    fn mem_fill(&mut self, kind: DataKind) -> Step
    {
        let count = self.pop_int("mem_fill")?;
        let value = self.pop()?;
        let dst = self.pop_ptr("mem_fill")?;
        let size = u64::from(kind.size(self.module.platform_bits));
        let len = octet_count(count, size, dst)?;
        ret_if!(len == 0, Ok(()));
        self.pass(dst, value, kind)?;
        let cell = self.mem.octets(dst, size)?;
        let rest = cell.repeat(usize::try_from(count - 1).unwrap_or(usize::MAX));
        self.mem.write_octets(dst + size, &rest)
    }

    /// Pop the start of a heap block and free it; null does nothing.
    ///
    /// # Returns
    ///
    /// `Ok`, or `DoubleFree` or `BadFree`.
    fn free(&mut self) -> Step
    {
        let addr = self.pop_ptr("free")?;
        self.mem.free(addr)
    }

    /// Push the top value again.
    ///
    /// # Returns
    ///
    /// `Ok`, or a trap when the stack is blank.
    fn dup(&mut self) -> Step
    {
        let top = self.stack.last().copied();
        self.push(top.ok_or_else(|| malformed("dup of a blank stack"))?)
    }
}

/// The octets in a count of cells.
///
/// # Arguments
///
/// * `count` - The count of cells.
/// * `size` - The octets in each cell.
/// * `addr` - The address of the first cell, for the trap.
///
/// # Returns
///
/// The octet count, or `OutOfBounds` when it does not fit an address.
fn octet_count(count: u128, size: u64, addr: u64) -> Result<u64, TrapKind>
{
    let wide = count.checked_mul(u128::from(size)).and_then(|w| u64::try_from(w).ok());
    wide.ok_or(TrapKind::OutOfBounds { addr, size: u32::MAX })
}

/// The number of a cell from 0, checked against a count of cells.
///
/// # Arguments
///
/// * `value` - The cell number, an integer.
/// * `len` - The number of cells.
/// * `first` - The number of the first cell: 0 or 1.
///
/// # Returns
///
/// The cell counted from 0, or `IndexOutOfRange`.
fn cell_of(value: Value, len: u64, first: u8) -> Result<u64, TrapKind>
{
    let Value::Int { kind, raw } = value
    else
    {
        return Err(malformed("index needs an integer"));
    };
    let wide = i128::try_from(raw).unwrap_or(i128::MAX);
    let index = tern!(kind.signed, raw as i128, wide);
    let lo = i128::from(first);
    let outside = index < lo || index >= lo + i128::from(len);
    ret_if!(outside, Err(TrapKind::IndexOutOfRange { index, first, len }));
    Ok((index - lo) as u64)
}

/// The number of a character from 0, checked against a count of
/// characters.
///
/// # Arguments
///
/// * `value` - The character number, an integer.
/// * `len` - The number of characters.
/// * `first` - The number of the first character: 0 or 1.
///
/// # Returns
///
/// The character counted from 0, or `CharOutOfRange`.
fn char_of(value: Value, len: u64, first: u8) -> Result<u64, TrapKind>
{
    cell_of(value, len, first).map_err(|e| match e
    {
        TrapKind::IndexOutOfRange { index, first, len } =>
        {
            TrapKind::CharOutOfRange { index, first, len }
        }
        other => other,
    })
}

/// The u8 offsets of a range of characters of text, counted from 1, both
/// ends included.
///
/// # Arguments
///
/// * `text` - The text.
/// * `start` - The first character.
/// * `end` - The last character.
///
/// # Returns
///
/// The start and the end past the last character, or `CharOutOfRange` or
/// `EndBeforeStart`.
fn char_span(text: &str, start: Value, end: Value) -> Result<(usize, usize), TrapKind>
{
    let count = text.chars().count() as u64;
    let (lo, hi) = (char_of(start, count, 1)?, char_of(end, count, 1)?);
    in_order(lo, hi, 1)?;
    let offset =
        |n: u64| text.char_indices().nth(n as usize).map_or(text.len(), |(i, _)| i);
    Ok((offset(lo), offset(hi + 1)))
}

/// Check that the last number of a range does not come before the first.
///
/// # Arguments
///
/// * `lo` - The first number, from 0.
/// * `hi` - The last number, from 0.
/// * `first` - The number the count starts at: 0 or 1.
///
/// # Returns
///
/// `Ok`, or `EndBeforeStart` with the numbers as written.
fn in_order(lo: u64, hi: u64, first: u8) -> Result<(), TrapKind>
{
    let written = |n: u64| i128::from(n) + i128::from(first);
    ret_if!(
        hi < lo,
        Err(TrapKind::EndBeforeStart { start: written(lo), end: written(hi) })
    );
    Ok(())
}

/// The number of a place a value goes in front of, from 0: a cell or a
/// character, or the end, which is the count.
///
/// # Arguments
///
/// * `value` - The number, an integer.
/// * `count` - The number of cells or characters.
/// * `first` - The number of the first one: 0 or 1.
///
/// # Returns
///
/// The place counted from 0, or `NoPlaceToInsert`.
fn place_of(value: Value, count: u64, first: u8) -> Result<u64, TrapKind>
{
    cell_of(value, count + 1, first).map_err(|e| match e
    {
        TrapKind::IndexOutOfRange { index, first, .. } =>
        {
            TrapKind::NoPlaceToInsert { index, first, len: count }
        }
        other => other,
    })
}
