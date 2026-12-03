use std::collections::BTreeSet;
use std::collections::HashMap;

use zakac_ast::stmt::CountMode;
use zakac_borrow_checker::each_stmt;
use zakac_ir_builder::fold::is_known;
use zakac_ir_builder::ir;
use zakac_ir_builder::ir::CmpOp;
use zakac_ir_builder::ir::Dest;
use zakac_ir_builder::ir::Expr;
use zakac_ir_builder::ir::ExprNode;
use zakac_ir_builder::ir::FmtPiece;
use zakac_ir_builder::ir::InfixOp;
use zakac_ir_builder::ir::LogicOp;
use zakac_ir_builder::ir::Place;
use zakac_ir_builder::ir::PrefixOp;
use zakac_ir_builder::ir::PrintValue;
use zakac_ir_builder::ir::SliceFrom;
use zakac_ir_builder::ir::Stmt;
use zakac_ir_builder::ir::fn_shape;
use zakac_ir_builder::ir::fresh_text;
use zakac_ir_builder::spans::spell_repeats;
use zakac_ir_builder::switch;
use zakac_ir_builder::switch::Table;
use zakac_ir_builder::value::Value;
use zakac_ir_builder::value::compare;
use zakac_ir_builder::value::convert;
use zakac_rust_sugars::do_for;
use zakac_rust_sugars::do_if;
use zakac_rust_sugars::extract;
use zakac_rust_sugars::ret_if;
use zakac_rust_sugars::tern;
use zakac_semcheck::host::HostFn;
use zakac_semcheck::kind::DataKind;
use zakac_semcheck::kind::IntKind;
use zakac_span::span::Span;

use crate::bc::FmtArg;
use crate::bc::ForeignCall;
use crate::bc::ForeignFn;
use crate::bc::Func;
use crate::bc::Module;
use crate::bc::Op;
use crate::bc::SliceSource;
use crate::bc::Slot;
use crate::bc::StaticCell;
use crate::bc::StaticSeq;
use crate::bc::TrapCode;
use crate::code::CodeBuilder;
use crate::code::Label;
use crate::options::EmitOptions;
use crate::options::ResultMode;
use crate::options::ScratchMode;

/// The name of the main function.
pub const MAIN_NAME: &str = "main";

/// The names of the slots that hold scratch values: values a statement
/// builds and uses before it ends. The slots of a counted loop live across
/// its block and are not among them.
const SCRATCH: &[&str] = &["%list", "%slice", "%ret", "%at", "%text", "%cell"];

/// Generate stack machine ops for a checked, folded module.
///
/// # Arguments
///
/// * `module` - The IR module.
/// * `platform_bits` - Bit count of the platform-sized integer kinds.
/// * `options` - How results reach the caller and where scratch values live.
///
/// # Returns
///
/// The op module. Its functions keep their IR indices; the main function
/// comes last.
pub fn emit(module: &ir::Module, platform_bits: u16, options: EmitOptions) -> Module
{
    // The backends write each cell, so a repeated cell is spelled out first.
    let spelled = spell_repeats(module);
    let module = &spelled;
    let rets = module.funcs.iter().map(|f| f.ret).collect();
    let globals = module.globals.iter().map(slot).collect();
    #[rustfmt::skip]
    let mut shared = Shared::builder().platform(platform_bits).rets(rets)
        .globals(globals).results(options.results).scratch(options.scratch)
        .foreign(module.foreign.clone()).build();
    let mut funcs: Vec<Func> =
        module.funcs.iter().map(|f| func(&mut shared, f)).collect();
    funcs.push(main_func(&mut shared, module));
    let main = funcs.len() as u32 - 1;
    #[rustfmt::skip]
    return Module::builder().platform_bits(platform_bits).maybe_built_for(module.built_for)
        .globals(shared.globals)
        .texts(shared.texts).seqs(shared.seqs).formats(shared.formats).funcs(funcs)
        .main(main).host(module.host).foreign(shared.foreign)
        .foreign_calls(shared.foreign_calls).build();
}

/// Make the slot of an IR slot.
///
/// # Arguments
///
/// * `s` - The IR slot.
///
/// # Returns
///
/// The slot.
fn slot(s: &ir::Slot) -> Slot { Slot::builder().name(&s.name).kind(s.kind).build() }

/// Generate one IR function.
///
/// # Arguments
///
/// * `shared` - State shared across functions.
/// * `f` - The function.
///
/// # Returns
///
/// The op function.
fn func(shared: &mut Shared, f: &ir::Func) -> Func
{
    let locals = f.locals.iter().map(slot).collect();
    let in_place = shared.results == ResultMode::InPlace;
    let mut g = FuncGen::new(shared, locals, f.span.shrink_to_hi());
    g.in_slot = in_place.then(|| given_back(f)).flatten();
    g.read_in_place = f.shared_params.iter().copied().collect();
    g.block(&f.block);
    let returns = matches!(f.block.last(), Some(Stmt::Return { .. }));
    do_if!(!returns, g.op(Op::Ret));
    g.finish(&f.name, f.params, f.ret)
}

/// Generate the main function from the top-level statements.
///
/// # Arguments
///
/// * `shared` - State shared across functions.
/// * `module` - The IR module that holds the statements.
///
/// # Returns
///
/// The op function.
fn main_func(shared: &mut Shared, module: &ir::Module) -> Func
{
    let mut g = FuncGen::new(shared, Vec::new(), module.span.shrink_to_hi());
    g.block(&module.main);
    g.op(Op::Ret);
    g.finish(MAIN_NAME, 0, None)
}

/// State shared across the functions of a module.
#[derive(bon::Builder)]
struct Shared
{
    /// Bit count of the platform-sized integer kinds.
    platform: u16,
    /// The result kind of each IR function.
    rets: Vec<Option<DataKind>>,
    /// How a list or struct result reaches the caller.
    results: ResultMode,
    /// Where the scratch values of a function live.
    scratch: ScratchMode,
    /// The global slots.
    globals: Vec<Slot>,
    /// Pooled print strings.
    #[builder(default)]
    texts: Vec<String>,
    /// The pool index of each string.
    #[builder(default)]
    text_index: HashMap<String, u32>,
    /// The pieces of each text built when the program runs.
    #[builder(default)]
    formats: Vec<Vec<FmtArg>>,
    /// The static lists.
    #[builder(default)]
    seqs: Vec<StaticSeq>,
    /// The C functions of the module.
    foreign: Vec<ForeignFn>,
    /// Each C call of a shape met so far.
    #[builder(default)]
    foreign_calls: Vec<ForeignCall>,
}

impl Shared
{
    /// The pool index of a string, adding it on first use.
    ///
    /// # Arguments
    ///
    /// * `text` - The string.
    ///
    /// # Returns
    ///
    /// The index.
    fn text(&mut self, text: &str) -> u32
    {
        ret_if!(let Some(i) = self.text_index.get(text), *i);
        let i = self.texts.len() as u32;
        self.texts.push(text.to_string());
        self.text_index.insert(text.to_string(), i);
        i
    }

    /// The index of a new static list, made from a list literal of known
    /// cells. A cell that is a plain list becomes a static list of its own
    /// first, so each one points back at an earlier one.
    ///
    /// # Arguments
    ///
    /// * `kind` - The plain list kind.
    /// * `cells` - The cells of the literal, each known.
    ///
    /// # Returns
    ///
    /// The index.
    fn static_seq(&mut self, kind: DataKind, cells: &[Expr]) -> u32
    {
        let cells = cells.iter().map(|c| self.static_cell(c)).collect();
        let s = self.seqs.len() as u32;
        self.seqs.push(StaticSeq::builder().kind(kind).cells(cells).build());
        s
    }

    /// One cell of a static list.
    ///
    /// # Arguments
    ///
    /// * `e` - The cell, a known value.
    ///
    /// # Returns
    ///
    /// The cell.
    ///
    /// # Panics
    ///
    /// When the value is not known; callers check [`is_known`] first.
    fn static_cell(&mut self, e: &Expr) -> StaticCell
    {
        match &e.node
        {
            ExprNode::Const(v) => StaticCell::Value(*v),
            ExprNode::SizeOf(kind) =>
            {
                let size = u128::from(kind.size(self.platform));
                let usize = int_kind(DataKind::USIZE);
                StaticCell::Value(Value::int(usize, size, self.platform))
            }
            ExprNode::BlankList => StaticCell::Blank,
            ExprNode::Text(text) => StaticCell::Text(self.text(text)),
            ExprNode::List(items) =>
            {
                StaticCell::Parts(items.iter().map(|i| self.static_cell(i)).collect())
            }
            ExprNode::Convert { operand, .. } =>
            {
                let ExprNode::List(items) = &operand.node
                else
                {
                    panic!("a static list cell converts a list literal");
                };
                StaticCell::Seq(self.static_seq(e.kind, items))
            }
            _ => panic!("a static list cell is known at compile time"),
        }
    }

    /// The index of a format, added as a new one.
    ///
    /// # Arguments
    ///
    /// * `args` - The pieces.
    ///
    /// # Returns
    ///
    /// The index.
    fn format(&mut self, args: Vec<FmtArg>) -> u32
    {
        self.formats.push(args);
        self.formats.len() as u32 - 1
    }
}

/// The jump targets of the innermost loop.
#[derive(Debug, Clone, Copy)]
struct LoopLabels
{
    /// Where `continue` goes.
    next: Label,
    /// Where `break` goes.
    exit: Label,
}

/// A counted-loop bound or step: a constant, or a local slot that holds
/// the value worked out once before the loop.
#[derive(Debug, Clone, Copy)]
enum Operand
{
    /// A constant.
    Const(Value),
    /// A local slot.
    Local(u32),
}

/// The parts of a counted loop the generator needs after its set-up.
#[derive(Debug, Clone, Copy)]
struct Counter
{
    /// The loop variable.
    var: Place,
    /// The kind of the loop variable.
    kind: DataKind,
    /// The unsigned kind of the same width.
    unsigned: DataKind,
    /// The last value.
    to: Operand,
    /// The step, positive.
    step: Operand,
}

/// Generator state for one function.
struct FuncGen<'s>
{
    /// State shared across functions.
    shared: &'s mut Shared,
    /// The ops.
    code: CodeBuilder,
    /// The local slots, growing as the generator adds temp slots.
    locals: Vec<Slot>,
    /// The enclosing loops, innermost last.
    loops: Vec<LoopLabels>,
    /// The local that lives in the caller's slot for the result.
    in_slot: Option<u32>,
    /// The parameters the function reads in the caller's storage: each slot
    /// holds the address of the caller's list or struct.
    read_in_place: BTreeSet<u32>,
    /// Scratch slots a statement before this one used, free to take again.
    free: Vec<u32>,
    /// Scratch slots the statements since the last one began have taken.
    taken: Vec<u32>,
}

impl<'s> FuncGen<'s>
{
    /// Start a function.
    ///
    /// # Arguments
    ///
    /// * `shared` - State shared across functions.
    /// * `locals` - The local slots from the IR.
    /// * `end` - The source region of ops outside each statement: a blank
    ///   region at the end of the declaration.
    ///
    /// # Returns
    ///
    /// The generator.
    fn new(shared: &'s mut Shared, locals: Vec<Slot>, end: Span) -> Self
    {
        let mut code = CodeBuilder::new();
        code.at(end);
        #[rustfmt::skip]
        return Self { shared, code, locals, loops: Vec::new(), in_slot: None,
            read_in_place: BTreeSet::new(), free: Vec::new(), taken: Vec::new() };
    }

    /// Finish the function.
    ///
    /// # Arguments
    ///
    /// * `name` - The function name.
    /// * `params` - The number of parameters.
    /// * `ret` - The result kind.
    ///
    /// # Returns
    ///
    /// The op function.
    fn finish(self, name: &str, params: u32, ret: Option<DataKind>) -> Func
    {
        let (code, spans) = self.code.finish().expect("each label is bound");
        let mut locals = self.locals;
        // A parameter read in place holds the address of the caller's value.
        for n in &self.read_in_place
        {
            let slot = &mut locals[*n as usize];
            slot.kind = slot.kind.pointer_to().as_borrowed();
        }
        #[rustfmt::skip]
        return Func::builder().name(name).params(params).maybe_ret(ret)
            .locals(locals).code(code).spans(spans).build();
    }

    /// Add an op.
    ///
    /// # Arguments
    ///
    /// * `op` - The op.
    fn op(&mut self, op: Op) { self.code.emit(op); }

    /// Add a local slot for a value the generator keeps. With shared scratch
    /// slots, a scratch value takes a free slot of its name and kind when a
    /// statement before this one left one.
    ///
    /// # Arguments
    ///
    /// * `name` - The slot name, starting with `%`.
    /// * `kind` - The data kind.
    ///
    /// # Returns
    ///
    /// The slot index.
    fn temp(&mut self, name: &str, kind: DataKind) -> u32
    {
        let scratch = SCRATCH.contains(&name);
        let shared = scratch && self.shared.scratch == ScratchMode::Shared;
        let fits = |n: &u32| {
            let slot = &self.locals[*n as usize];
            slot.name == name && slot.kind == kind
        };
        let found = shared.then(|| self.free.iter().position(fits)).flatten();
        let n = found.map_or_else(
            || {
                self.locals.push(Slot::builder().name(name).kind(kind).build());
                self.locals.len() as u32 - 1
            },
            |at| self.free.swap_remove(at),
        );
        do_if!(scratch, self.taken.push(n));
        n
    }

    /// The slot at a place.
    ///
    /// # Arguments
    ///
    /// * `place` - The place.
    ///
    /// # Returns
    ///
    /// The slot.
    fn slot_at(&self, place: Place) -> &Slot
    {
        match place
        {
            Place::Global(n) => &self.shared.globals[n as usize],
            Place::Local(n) => &self.locals[n as usize],
        }
    }

    /// Push the address of the block that holds a slot.
    ///
    /// # Arguments
    ///
    /// * `place` - The slot.
    fn addr_of(&mut self, place: Place)
    {
        let op = self.addr_op(place);
        self.op(op);
    }

    /// The op that pushes the address of the block that holds a slot.
    ///
    /// # Arguments
    ///
    /// * `place` - The slot.
    ///
    /// # Returns
    ///
    /// The op.
    fn addr_op(&self, place: Place) -> Op
    {
        match place
        {
            Place::Global(n) => Op::GlobalAddr(n),
            Place::Local(n) if self.in_slot == Some(n) => Op::ResultAddr,
            Place::Local(n) if self.read_in_place.contains(&n) => Op::LocalRef(n),
            Place::Local(n) => Op::LocalAddr(n),
        }
    }

    /// Set a slot that holds a list, a struct or a slice. A slice, and a
    /// literal whose cells read nothing of the slot, are built in the slot
    /// itself; each other value is built elsewhere and duplicated in, so a
    /// value that reads the slot, as `l = [l[1], l[0]]` does, sees it whole.
    ///
    /// # Arguments
    ///
    /// * `place` - The slot.
    /// * `value` - The value.
    fn set_block(&mut self, place: Place, value: &Expr)
    {
        let base = self.addr_op(place);
        match &value.node
        {
            ExprNode::List(cells) if cells.iter().all(|c| apart_from(c, place)) =>
            {
                self.fill_at(base, value.kind, Some(cells))
            }
            ExprNode::MakeSlice { .. } =>
            {
                self.make_slice(base, value);
                self.op(Op::Pop);
            }
            ExprNode::Text(_) | ExprNode::Format(_) =>
            {
                self.text_at(base, value);
                self.op(Op::Pop);
            }
            ExprNode::Host { func, args } =>
            {
                self.host(base, *func, args);
                self.op(Op::Pop);
            }
            ExprNode::CField { .. } =>
            {
                self.c_field_at(base, value);
                self.op(Op::Pop);
            }
            _ =>
            {
                self.op(base);
                self.fill_list(value);
            }
        }
    }

    /// Read a list or text field of a C struct into a block and push the
    /// address of the block.
    ///
    /// # Arguments
    ///
    /// * `dest` - The op that pushes the address of the block.
    /// * `e` - The [`ExprNode::CField`] expression.
    fn c_field_at(&mut self, dest: Op, e: &Expr)
    {
        let ExprNode::CField { base, offset } = &e.node
        else
        {
            panic!("c_field_at takes a field of a C struct");
        };
        self.op(dest);
        self.expr(base);
        self.op(Op::CLoad { kind: e.kind, offset: *offset });
    }

    /// Make a slice in a block and push the address of the block. The source,
    /// the start and the length run first, and the op reads the source
    /// before it writes the block, so the block can be the source itself.
    ///
    /// # Arguments
    ///
    /// * `dest` - The op that pushes the address of the block.
    /// * `e` - The [`ExprNode::MakeSlice`] expression.
    fn make_slice(&mut self, dest: Op, e: &Expr)
    {
        let ExprNode::MakeSlice { source, start, len, from, checked } = &e.node
        else
        {
            panic!("make_slice takes a slice expression");
        };
        self.op(dest);
        self.expr(source);
        self.expr(start);
        self.expr(len);
        let cell = tern!(e.kind.is_text(), Some(DataKind::U8), e.kind.cell_kind());
        let cell = cell.expect("a slice has cells");
        let stride = cell.size(self.shared.platform);
        let from = match from
        {
            SliceFrom::List(_) if *checked => SliceSource::Checked,
            SliceFrom::List(n) => SliceSource::List(*n),
            SliceFrom::Slice => SliceSource::Slice,
            SliceFrom::Block => SliceSource::Block,
        };
        self.op(Op::MakeSlice { stride, from });
        // A range of text keeps whole characters; the whole text keeps them
        // too.
        let text = e.kind.is_text();
        do_if!(text && !checked, self.op(Op::TextEdges));
        ret_if!(!e.kind.is_seq() && !e.kind.is_text());
        // A view of a list or text lends its cells: a room of 0, which `own`
        // copies.
        let word = u32::from(self.shared.platform / 8);
        self.op(Op::Dup);
        self.op(Op::Push(usize_value(2, self.shared.platform)));
        self.op(Op::PtrAdd(word));
        self.op(Op::Push(usize_value(0, self.shared.platform)));
        self.op(Op::Store(DataKind::USIZE));
    }

    /// Write text in a slot and push the address of the slot: static text,
    /// or text built from its pieces. A piece that is a fresh text of its
    /// own is dropped once its text is written.
    ///
    /// # Arguments
    ///
    /// * `dest` - The op that pushes the address of the slot.
    /// * `e` - The [`ExprNode::Text`] or [`ExprNode::Format`] expression.
    fn text_at(&mut self, dest: Op, e: &Expr)
    {
        self.op(dest);
        ret_if!(let ExprNode::Text(text) = &e.node, {
            let t = self.shared.text(text);
            self.op(Op::Text(t));
        });
        let ExprNode::Format(pieces) = &e.node
        else
        {
            panic!("text_at takes text");
        };
        let mut args = Vec::with_capacity(pieces.len());
        let mut fresh = Vec::new();
        for piece in pieces
        {
            args.push(match piece
            {
                FmtPiece::Text(text) => FmtArg::Text(self.shared.text(text)),
                FmtPiece::Value(v) =>
                {
                    fresh.extend(self.read_operand(&stored(v)));
                    FmtArg::Value(v.kind)
                }
            });
        }
        let f = self.shared.format(args);
        self.op(Op::Format(f));
        do_for!((slot, kind) in fresh, self.drop_local(slot, kind));
    }

    /// Push a value that is read and not kept: a value that holds text and
    /// is made for the read alone, as a format, a call or a list literal
    /// makes it, goes to a slot the caller drops after the read.
    ///
    /// # Arguments
    ///
    /// * `e` - The value.
    ///
    /// # Returns
    ///
    /// The slot to drop and its kind, for a fresh value that holds text.
    fn read_operand(&mut self, e: &Expr) -> Option<(u32, DataKind)>
    {
        let name = match &e.node
        {
            ExprNode::Format(_) => "%text",
            ExprNode::Call { .. }
            | ExprNode::CallValue { .. }
            | ExprNode::Wait(_)
            | ExprNode::Receive(_) => "%ret",
            ExprNode::List(_) | ExprNode::Own { .. } => "%list",
            _ => "",
        };
        ret_if!(!fresh_text(e), self.expr(e), None);
        let slot = self.temp(name, e.kind);
        let at = Op::LocalAddr(slot);
        match &e.node
        {
            ExprNode::Call { func, args, .. } =>
            {
                self.call_into(Some(at), Target::Fn(*func), args)
            }
            ExprNode::CallValue { callee, args } =>
            {
                self.call_into(Some(at), Target::Value(callee), args)
            }
            ExprNode::Wait(thread) => self.wait_into(Some(at), thread, e.kind),
            ExprNode::Receive(pipe) => self.receive_into(at, pipe, e.kind),
            ExprNode::List(cells) => self.build_list(at, e.kind, Some(cells)),
            ExprNode::CField { .. } => self.c_field_at(at, e),
            ExprNode::Own { .. } =>
            {
                self.op(at);
                self.put(e);
                self.op(at);
            }
            _ => self.text_at(at, e),
        }
        Some((slot, e.kind))
    }

    /// Drop the value in a local slot.
    ///
    /// # Arguments
    ///
    /// * `slot` - The slot.
    /// * `kind` - Its kind, which holds text.
    fn drop_local(&mut self, slot: u32, kind: DataKind)
    {
        self.op(Op::LocalAddr(slot));
        self.op(Op::Drop(kind));
    }

    /// Push the value of a slot, read from its block.
    ///
    /// # Arguments
    ///
    /// * `place` - The slot.
    fn load(&mut self, place: Place)
    {
        let kind = self.slot_at(place).kind.read_kind();
        self.addr_of(place);
        do_if!(!kind.is_aggregate(), self.op(Op::Load(kind)));
    }

    /// Set the value of a slot, written to its block.
    ///
    /// # Arguments
    ///
    /// * `place` - The slot.
    /// * `value` - Pushes the value.
    fn store(&mut self, place: Place, value: impl FnOnce(&mut Self))
    {
        let kind = self.slot_at(place).kind.read_kind();
        self.addr_of(place);
        value(self);
        self.op(Op::Store(kind));
    }

    /// Fill the list or struct at the address on the stack with a value of
    /// its kind: zero octets for a blank one, else a duplicate of the value.
    ///
    /// # Arguments
    ///
    /// * `value` - The list value.
    fn fill_list(&mut self, value: &Expr)
    {
        ret_if!(value.node == ExprNode::BlankList, self.op(Op::Zero(value.kind)));
        ret_if!(let Some(s) = self.static_plain(value), {
            self.op(Op::StaticSeq(s));
            self.op(Op::Pop);
        });
        let list = &value.node;
        let known =
            tern!(let ExprNode::List(c) = list, self.static_cells(value.kind, c), None);
        match known
        {
            Some(s) => self.op(Op::SeqAddr(s)),
            None => self.expr(value),
        }
        self.op(Op::Blit(value.kind));
    }

    /// The static list of a counted list or struct literal whose cells are
    /// known at compile time, which fills a slot with one blit in place of a
    /// store for each cell or field.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind of the literal.
    /// * `cells` - Its cells or fields.
    ///
    /// # Returns
    ///
    /// The index of the static list, or `None` for a literal with no cells,
    /// or one with a cell known when the program runs.
    fn static_cells(&mut self, kind: DataKind, cells: &[Expr]) -> Option<u32>
    {
        let shape = kind.is_list() || kind.is_struct();
        let known = shape && !cells.is_empty() && cells.iter().all(is_known);
        known.then(|| self.shared.static_seq(kind, cells))
    }

    /// The static list that a plain list made from a literal of known cells
    /// points at.
    ///
    /// # Arguments
    ///
    /// * `value` - The value.
    ///
    /// # Returns
    ///
    /// The index of the static list, or `None` for each other value.
    fn static_plain(&mut self, value: &Expr) -> Option<u32>
    {
        // A box is counted and shared, so it never points at static cells.
        ret_if!(value.kind.is_box(), None);
        let ExprNode::Convert { operand, .. } = &value.node
        else
        {
            return None;
        };
        let ExprNode::List(items) = &operand.node
        else
        {
            return None;
        };
        let known = value.kind.is_seq() && is_known(value);
        known.then(|| self.shared.static_seq(value.kind, items))
    }

    /// Write a value at the address on the stack: a list or a struct is
    /// copied, each other value stored.
    ///
    /// # Arguments
    ///
    /// * `value` - The value.
    fn put(&mut self, value: &Expr)
    {
        ret_if!(value.kind.is_aggregate(), self.fill_list(value));
        self.expr(value);
        self.op(Op::Store(value.kind));
    }

    /// Build a list or struct value in a slot of its own and push its address.
    ///
    /// # Arguments
    ///
    /// * `kind` - The list kind.
    /// * `cells` - The cells; none for a blank list.
    fn spill_list(&mut self, kind: DataKind, cells: Option<&[Expr]>)
    {
        let slot = self.temp("%list", kind);
        self.build_list(Op::LocalAddr(slot), kind, cells);
    }

    /// Build a list or struct value at an address and push the address.
    ///
    /// # Arguments
    ///
    /// * `base` - The op that pushes the address.
    /// * `kind` - The list kind.
    /// * `cells` - The cells; none for a blank list.
    fn build_list(&mut self, base: Op, kind: DataKind, cells: Option<&[Expr]>)
    {
        self.fill_at(base, kind, cells);
        self.op(base);
    }

    /// Build a list or struct value at an address.
    ///
    /// # Arguments
    ///
    /// * `base` - The op that pushes the address.
    /// * `kind` - The list kind.
    /// * `cells` - The cells; none for a blank list.
    fn fill_at(&mut self, base: Op, kind: DataKind, cells: Option<&[Expr]>)
    {
        self.op(base);
        let Some(cells) = cells
        else
        {
            return self.op(Op::Zero(kind));
        };
        ret_if!(let Some(s) = self.static_cells(kind, cells), {
            self.op(Op::SeqAddr(s));
            self.op(Op::Blit(kind));
        });
        let platform = self.shared.platform;
        let stride = kind.as_list().map_or(0, |l| l.cell.size(platform));
        // A cell steps `i` strides; a field steps its offset in octets.
        let step = |i: usize| {
            kind.as_struct().map_or((i as u32, stride), |s| (s.offset(i, platform), 1))
        };
        for (i, cell) in cells.iter().enumerate()
        {
            do_if!(i > 0, {
                self.op(base);
                let (count, scale) = step(i);
                self.op(Op::Push(usize_value(u128::from(count), platform)));
                self.op(Op::PtrAdd(scale));
            });
            self.put(cell);
        }
    }

    /// Push the address of a list cell. A cell number not proved in range is
    /// checked first.
    ///
    /// # Arguments
    ///
    /// * `e` - The address expression, a pointer to the cell kind.
    /// * `list` - The list, or a pointer to it.
    /// * `index` - The cell number.
    /// * `bounds` - The number of cells, and of the first cell.
    /// * `checked` - Whether the number is known to be in range.
    fn cell_addr(
        &mut self, e: &Expr, list: &Expr, index: &Expr, bounds: (u32, u8),
        checked: bool,
    )
    {
        let (len, first) = bounds;
        self.expr(list);
        self.expr(index);
        do_if!(!checked || first != 0, self.op(Op::Index { len, first }));
        self.op(Op::PtrAdd(self.stride(e.kind)));
    }

    /// Set the address a heap statement keeps.
    ///
    /// # Arguments
    ///
    /// * `dest` - Where the address goes.
    /// * `value` - Pushes the address.
    fn store_dest(&mut self, dest: &Dest, value: impl FnOnce(&mut Self))
    {
        match dest
        {
            Dest::Slot(place) => self.store(*place, value),
            Dest::Mem(at) => self.store_mem(at, value),
        }
    }

    /// Replace the address a heap statement keeps with one worked out from
    /// it.
    ///
    /// # Arguments
    ///
    /// * `dest` - Where the address lives.
    /// * `then` - Turns the address on the stack into the new one.
    fn update_dest(&mut self, dest: &Dest, then: impl FnOnce(&mut Self))
    {
        match dest
        {
            Dest::Slot(place) => self.update_slot(*place, then),
            Dest::Mem(at) => self.update_mem(at, then),
        }
    }

    /// Replace the value of a slot with one worked out from it.
    ///
    /// # Arguments
    ///
    /// * `place` - The slot.
    /// * `then` - Turns the value on the stack into the new one.
    fn update_slot(&mut self, place: Place, then: impl FnOnce(&mut Self))
    {
        self.store(place, |g| {
            g.load(place);
            then(g);
        });
    }

    /// Replace the pointer at an address with one worked out from it. The
    /// address is worked out once.
    ///
    /// # Arguments
    ///
    /// * `at` - The address, of a pointer to a pointer.
    /// * `then` - Turns the pointer on the stack into the new one.
    fn update_mem(&mut self, at: &Expr, then: impl FnOnce(&mut Self))
    {
        let kind = held_kind(at);
        self.store_mem(at, |g| {
            g.op(Op::Dup);
            g.op(Op::Load(kind));
            then(g);
        });
    }

    /// Write a pointer at an address.
    ///
    /// # Arguments
    ///
    /// * `at` - The address, of a pointer to a pointer.
    /// * `value` - Pushes the pointer.
    fn store_mem(&mut self, at: &Expr, value: impl FnOnce(&mut Self))
    {
        self.expr(at);
        value(self);
        self.op(Op::Store(held_kind(at)));
    }

    /// Generate statements in order.
    ///
    /// # Arguments
    ///
    /// * `stmts` - The statements.
    fn block(&mut self, stmts: &[Stmt])
    {
        do_for!(s in stmts, self.stmt(s));
    }

    /// Generate a statement; its ops get its source region.
    ///
    /// # Arguments
    ///
    /// * `s` - The statement.
    fn stmt(&mut self, s: &Stmt)
    {
        // The scratch values of the statements before this one are dead.
        let done = std::mem::take(&mut self.taken);
        self.free.extend(done);
        let outer = self.code.at(s.span());
        self.stmt_ops(s);
        self.code.at(outer);
    }

    /// Generate the ops of a statement.
    ///
    /// # Arguments
    ///
    /// * `s` - The statement.
    fn stmt_ops(&mut self, s: &Stmt)
    {
        match s
        {
            Stmt::Set { place, value, .. } if value.kind.is_aggregate() =>
            {
                self.set_block(*place, value)
            }
            Stmt::Set { place, value, .. } => self.store(*place, |g| g.expr(value)),
            Stmt::Wait { thread, kind, .. } => self.wait_stmt(thread, *kind),
            Stmt::Send { pipe, value, .. } =>
            {
                let slot = self.temp("%cell", value.kind);
                self.op(Op::LocalAddr(slot));
                self.put(value);
                self.expr(pipe);
                self.op(Op::LocalAddr(slot));
                self.op(Op::PipeSend(value.kind));
            }
            Stmt::Close { pipe, .. } =>
            {
                self.expr(pipe);
                self.op(Op::PipeClose);
            }
            Stmt::Sleep { ms, .. } =>
            {
                self.expr(ms);
                self.op(Op::Sleep);
            }
            Stmt::Select { pipes, slots, ms, idle, chosen, .. } =>
            {
                self.store(*chosen, |g| {
                    pipes.iter().zip(slots).for_each(|(p, s)| {
                        g.addr_of(*s);
                        g.expr(p);
                    });
                    do_if!(let Some(ms) = ms, g.expr(ms));
                    let (arms, timed) = (pipes.len() as u32, ms.is_some());
                    g.op(Op::Select { arms, timed, idle: *idle });
                })
            }
            Stmt::Lock { obj, .. } =>
            {
                self.expr(obj);
                self.op(Op::Lock);
            }
            Stmt::AtomicAdd { addr, value, sub, .. } =>
            {
                self.expr(addr);
                self.expr(value);
                self.op(Op::AtomicAdd(value.kind, *sub));
            }
            Stmt::Unlock { obj, .. } =>
            {
                self.expr(obj);
                self.op(Op::Unlock);
            }
            Stmt::Print { value: PrintValue::Expr(e), .. } =>
            {
                let fresh = self.read_operand(&stored(e));
                let print = match e.kind
                {
                    k if k.as_enum().is_some() || k.is_fn() => Op::PrintEnum(k),
                    k if k.is_aggregate() => Op::PrintList(k),
                    _ => Op::Print,
                };
                self.op(print);
                do_if!(let Some((slot, kind)) = fresh, self.drop_local(slot, kind));
            }
            Stmt::Halt { cause, value, .. } =>
            {
                do_if!(let Some(v) = value, _ = self.read_operand(v));
                self.op(Op::Halt {
                    cause: *cause,
                    kind: value.as_ref().map(|v| v.kind),
                });
            }
            Stmt::Print { value: PrintValue::Text(text), .. } =>
            {
                let i = self.shared.text(text);
                self.op(Op::PrintText(i));
            }
            Stmt::If { cond, then, els, .. } => self.if_stmt(cond, then, els),
            Stmt::Loop { init, cond, update, block, .. } =>
            {
                self.loop_stmt(init, cond, update, block)
            }
            Stmt::Counted { var, from, to, step, mode, block, .. } =>
            {
                self.counted(*var, from, to, step.as_ref(), *mode, block)
            }
            Stmt::Break { .. } => self.leave(|l| l.exit),
            Stmt::Continue { .. } => self.leave(|l| l.next),
            Stmt::Return { value, .. } =>
            {
                do_if!(let Some(e) = value, self.result(e));
                self.op(Op::Ret);
            }
            Stmt::Call { func, args, .. } => self.call_stmt(Target::Fn(*func), args),
            Stmt::Foreign { func, args, .. } => self.foreign_stmt(*func, args),
            Stmt::CallValue { callee, args, .. } =>
            {
                self.call_stmt(Target::Value(callee), args)
            }
            // The VM runs one thread at a time, so each store is whole and in
            // order.
            Stmt::Store { addr, value, .. } | Stmt::AtomicSet { addr, value, .. } =>
            {
                self.expr(addr);
                self.put(value);
            }
            Stmt::Alloc { dest, count, unit, .. } =>
            {
                let stride = self.unit_size(*unit);
                self.store_dest(dest, |g| g.count(count, Op::Alloc(stride)));
            }
            Stmt::Resize { dest, count, unit, .. } =>
            {
                let stride = self.unit_size(*unit);
                self.update_dest(dest, |g| g.count(count, Op::Realloc(stride)));
            }
            Stmt::Free { dest, .. } => self.update_dest(dest, |g| g.free()),
            Stmt::CStore { base, offset, value, .. } =>
            {
                self.expr(base);
                self.expr(value);
                self.op(Op::CStore { kind: value.kind, offset: *offset });
            }
            Stmt::Leave { value, grant, .. } =>
            {
                self.expr(value);
                self.op(tern!(*grant, Op::CLeave(value.kind), Op::CRevoke));
            }
            Stmt::Blit { src, dst, count, unit, overlap, .. } =>
            {
                let stride = self.unit_size(*unit);
                do_for!(e in [src, count, dst], self.expr(e));
                self.op(tern!(*overlap, Op::MemMove(stride), Op::MemBlit(stride)));
            }
            Stmt::Rings { act, octets, .. } =>
            {
                do_if!(let Some(o) = octets, self.expr(o));
                self.op(Op::Rings(*act));
            }
            Stmt::Fill { dst, count, value, .. } =>
            {
                do_for!(e in [dst, value, count], self.expr(e));
                self.op(Op::MemFill(value.kind));
            }
            Stmt::Drop { dest, kind, .. } =>
            {
                self.dest_addr(dest);
                self.op(Op::Drop(*kind));
            }
            Stmt::AddCell { dest, kind, value, .. } =>
            {
                self.add_cell(dest, *kind, value)
            }
            Stmt::RemoveCell { dest, kind, .. } =>
            {
                self.dest_addr(dest);
                self.op(Op::RemoveCell(*kind));
            }
            Stmt::SetRow { dest, kind, index, value, .. } =>
            {
                self.set_row(dest, *kind, index, value)
            }
            Stmt::RemoveRow { dest, kind, index, .. } =>
            {
                self.dest_addr(dest);
                let fresh = self.index_addr(index);
                self.op(Op::RemoveRow(*kind));
                do_if!(let Some((slot, kind)) = fresh, self.drop_local(slot, kind));
            }
            Stmt::SetChar { dest, index, first, value, .. } =>
            {
                self.dest_addr(dest);
                self.expr(index);
                self.expr(value);
                self.op(Op::SetChar { first: *first });
            }
            Stmt::AddText { dest, value, .. } =>
            {
                self.dest_addr(dest);
                let fresh = self.read_operand(value);
                self.op(Op::AddText(value.kind));
                do_if!(let Some((slot, kind)) = fresh, self.drop_local(slot, kind));
            }
            Stmt::Insert { dest, kind, index, first, value, .. } if kind.is_text() =>
            {
                self.dest_addr(dest);
                self.expr(index);
                let fresh = self.read_operand(value);
                self.op(Op::InsertText { kind: value.kind, first: *first });
                do_if!(let Some((slot, kind)) = fresh, self.drop_local(slot, kind));
            }
            Stmt::Replace { dest, start, end, chars, value, .. } =>
            {
                self.dest_addr(dest);
                self.expr(start);
                self.expr(end);
                let fresh = self.read_operand(value);
                self.op(Op::ReplaceText { kind: value.kind, chars: *chars });
                do_if!(let Some((slot, kind)) = fresh, self.drop_local(slot, kind));
            }
            Stmt::Insert { dest, kind, index, first, value, .. } =>
            {
                let slot = self.temp("%cell", value.kind);
                self.op(Op::LocalAddr(slot));
                self.put(value);
                self.dest_addr(dest);
                self.expr(index);
                self.op(Op::LocalAddr(slot));
                self.op(Op::InsertCell { kind: *kind, first: *first });
            }
        }
    }

    /// Push the address of a place.
    ///
    /// # Arguments
    ///
    /// * `dest` - The place.
    fn dest_addr(&mut self, dest: &Dest)
    {
        match dest
        {
            Dest::Slot(place) => self.addr_of(*place),
            Dest::Mem(at) => self.expr(at),
        }
    }

    /// Add a value as a new last cell of a plain list. The value is
    /// worked out first, in a slot of its own, so it reads the list as it
    /// was before the add.
    ///
    /// # Arguments
    ///
    /// * `dest` - The list.
    /// * `kind` - The list kind.
    /// * `value` - The new cell.
    fn add_cell(&mut self, dest: &Dest, kind: DataKind, value: &Expr)
    {
        let slot = self.temp("%cell", value.kind);
        self.op(Op::LocalAddr(slot));
        self.put(value);
        self.dest_addr(dest);
        self.op(Op::LocalAddr(slot));
        self.op(Op::AddCell(kind));
    }

    /// Give a row of a ဇယား its value. The index and the value are worked
    /// out first, each in a slot of its own, so both read the ဇယား as it was
    /// before the set; the op moves both out of their slots.
    ///
    /// # Arguments
    ///
    /// * `dest` - The ဇယား.
    /// * `kind` - The ဇယား kind.
    /// * `index` - The index, owned.
    /// * `value` - The value, owned.
    fn set_row(&mut self, dest: &Dest, kind: DataKind, index: &Expr, value: &Expr)
    {
        let at = self.temp("%cell", index.kind);
        self.op(Op::LocalAddr(at));
        self.put(index);
        let cell = self.temp("%cell", value.kind);
        self.op(Op::LocalAddr(cell));
        self.put(value);
        self.dest_addr(dest);
        self.op(Op::LocalAddr(at));
        self.op(Op::LocalAddr(cell));
        self.op(Op::SetRow(kind));
    }

    /// Push the address of an index read where it is: an aggregate is read in
    /// place, or built in a slot when it is fresh; each other value is put in
    /// a slot of its own.
    ///
    /// # Arguments
    ///
    /// * `index` - The index.
    ///
    /// # Returns
    ///
    /// The slot of a fresh value, which the caller drops after the op.
    fn index_addr(&mut self, index: &Expr) -> Option<(u32, DataKind)>
    {
        ret_if!(index.kind.is_aggregate(), self.read_operand(index));
        let slot = self.temp("%cell", index.kind);
        self.op(Op::LocalAddr(slot));
        self.put(index);
        self.op(Op::LocalAddr(slot));
        None
    }

    /// Push an element count, then add a heap op that takes it.
    ///
    /// # Arguments
    ///
    /// * `count` - The count.
    /// * `op` - The heap op.
    fn count(&mut self, count: &Expr, op: Op)
    {
        self.expr(count);
        self.op(op);
    }

    /// Release the heap block whose address is on the stack and push null in
    /// its place.
    fn free(&mut self)
    {
        self.op(Op::Free);
        self.op(Op::Push(Value::NULL));
    }

    /// The stride of a heap statement.
    ///
    /// # Arguments
    ///
    /// * `unit` - The element kind; none for a count in octets.
    ///
    /// # Returns
    ///
    /// The element size, or 1.
    fn unit_size(&self, unit: Option<DataKind>) -> u32
    {
        unit.map_or(1, |k| k.size(self.shared.platform))
    }

    /// The element size of a pointer kind.
    ///
    /// # Arguments
    ///
    /// * `ptr` - The pointer kind, not the opaque one.
    ///
    /// # Returns
    ///
    /// The size of the pointee.
    fn stride(&self, ptr: DataKind) -> u32
    {
        extract!(Some(pointee) = ptr.pointee(), "pointer math needs a pointee");
        pointee.size(self.shared.platform)
    }

    /// Jump out of the innermost loop.
    ///
    /// # Arguments
    ///
    /// * `pick` - Picks the target from the loop labels.
    fn leave(&mut self, pick: impl Fn(LoopLabels) -> Label)
    {
        extract!(Some(labels) = self.loops.last().copied(), "break outside a loop");
        self.code.jump(pick(labels));
    }

    /// Generate an `if` statement.
    ///
    /// # Arguments
    ///
    /// * `cond` - The condition.
    /// * `then` - Statements when it holds.
    /// * `els` - Statements when it does not.
    fn if_stmt(&mut self, cond: &Expr, then: &[Stmt], els: &[Stmt])
    {
        ret_if!(let Some(t) = switch::table(cond, then, els), self.table_stmt(&t));
        let other = self.code.label();
        self.expr(cond);
        self.code.jump_if_false(other);
        self.block(then);
        ret_if!(els.is_empty(), self.code.bind(other));
        let end = self.code.label();
        do_if!(!ends_in_jump(then), self.code.jump(end));
        self.code.bind(other);
        self.block(els);
        self.code.bind(end);
    }

    /// Generate a switch through a table: the row is the subject less the
    /// smallest case, wrapped to the kind of the subject, and the default
    /// statements stand right after the `jump` op of the last row.
    ///
    /// # Arguments
    ///
    /// * `t` - The table.
    fn table_stmt(&mut self, t: &Table<'_>)
    {
        self.expr(t.subject);
        self.op(Op::Push(t.low));
        self.op(Op::Wrap(InfixOp::Sub));
        self.op(Op::JumpTable(t.rows.len() as u32));
        let arms: Vec<Label> = t.arms.iter().map(|_| self.code.label()).collect();
        let (default, end) = (self.code.label(), self.code.label());
        let target = |row: &Option<usize>| row.map_or(default, |a| arms[a]);
        let targets: Vec<Label> = t.rows.iter().map(target).collect();
        do_for!(label in targets, self.code.jump(label));
        self.code.bind(default);
        self.block(t.default);
        do_if!(!ends_in_jump(t.default), self.code.jump(end));
        for (label, (_, stmts)) in arms.into_iter().zip(&t.arms)
        {
            self.code.bind(label);
            self.block(stmts);
            do_if!(!ends_in_jump(stmts), self.code.jump(end));
        }
        self.code.bind(end);
    }

    /// Generate a while or generic loop.
    ///
    /// # Arguments
    ///
    /// * `init` - Statements before the first test.
    /// * `cond` - The condition.
    /// * `update` - Statements after each round.
    /// * `block` - The loop statements.
    fn loop_stmt(&mut self, init: &[Stmt], cond: &Expr, update: &[Stmt], block: &[Stmt])
    {
        self.block(init);
        let head = self.code.label();
        let next = self.code.label();
        let exit = self.code.label();
        self.code.bind(head);
        self.expr(cond);
        self.code.jump_if_false(exit);
        self.in_loop(LoopLabels { next, exit }, block);
        self.code.bind(next);
        self.block(update);
        self.code.jump(head);
        self.code.bind(exit);
    }

    /// Generate loop statements with `break` and `continue` going to
    /// `labels`.
    ///
    /// # Arguments
    ///
    /// * `labels` - The loop labels.
    /// * `block` - The loop statements.
    fn in_loop(&mut self, labels: LoopLabels, block: &[Stmt])
    {
        self.loops.push(labels);
        self.block(block);
        self.loops.pop();
    }

    /// Generate a counted loop. The bounds and the step are worked out once,
    /// in source order, before the first round. A step that is not positive
    /// stops the program.
    ///
    /// # Arguments
    ///
    /// * `var` - The loop variable.
    /// * `from` - The first value.
    /// * `to` - The last value.
    /// * `step` - The step; one when absent.
    /// * `mode` - The direction.
    /// * `block` - The loop statements.
    fn counted(
        &mut self, var: Place, from: &Expr, to: &Expr, step: Option<&Expr>,
        mode: CountMode, block: &[Stmt],
    )
    {
        let kind = from.kind;
        self.store(var, |g| g.expr(from));
        let to_op = self.operand("%to", to);
        let one = Value::int(int_kind(kind), 1, self.shared.platform);
        let step_op = step.map_or(Operand::Const(one), |s| self.operand("%step", s));
        self.check_step(step_op, kind);
        let unsigned = unsigned_of(kind);
        let c = Counter { var, kind, unsigned, to: to_op, step: step_op };
        let up = match mode
        {
            CountMode::Increase => Some(true),
            CountMode::Decrease => Some(false),
            CountMode::Count => self.static_direction(from, to),
        };
        match up
        {
            Some(up) => self.known_direction(c, up, block),
            None => self.runtime_direction(c, block),
        }
    }

    /// The direction of a counting loop whose bounds are both constants.
    ///
    /// # Arguments
    ///
    /// * `from` - The first value.
    /// * `to` - The last value.
    ///
    /// # Returns
    ///
    /// `Some(true)` to count up, `Some(false)` to count down, `None` when the
    /// direction is known at run time alone.
    fn static_direction(&self, from: &Expr, to: &Expr) -> Option<bool>
    {
        let (from, to) = (from.as_const()?, to.as_const()?);
        compare(CmpOp::Le, from, to).ok()
    }

    /// Evaluate a counted-loop operand once.
    ///
    /// # Arguments
    ///
    /// * `name` - The temp slot name for a value that is not constant.
    /// * `e` - The expression.
    ///
    /// # Returns
    ///
    /// The constant, or the local slot that holds the value.
    fn operand(&mut self, name: &str, e: &Expr) -> Operand
    {
        ret_if!(let Some(v) = e.as_const(), Operand::Const(v));
        let n = self.temp(name, e.kind);
        self.store(Place::Local(n), |g| g.expr(e));
        Operand::Local(n)
    }

    /// Push a counted-loop operand.
    ///
    /// # Arguments
    ///
    /// * `operand` - The operand.
    fn push(&mut self, operand: Operand)
    {
        match operand
        {
            Operand::Const(v) => self.op(Op::Push(v)),
            Operand::Local(n) => self.load(Place::Local(n)),
        }
    }

    /// Push a counted-loop operand converted to an unsigned kind.
    ///
    /// # Arguments
    ///
    /// * `operand` - The operand.
    /// * `c` - The loop.
    fn push_unsigned(&mut self, operand: Operand, c: Counter)
    {
        let platform = self.shared.platform;
        let as_unsigned = |v| convert(v, c.unsigned, platform).unwrap_or(v);
        ret_if!(let Operand::Const(v) = operand, self.op(Op::Push(as_unsigned(v))));
        self.push(operand);
        do_if!(c.kind != c.unsigned, self.op(Op::Convert(c.unsigned)));
    }

    /// Push the loop variable converted to an unsigned kind.
    ///
    /// # Arguments
    ///
    /// * `c` - The loop.
    fn load_unsigned(&mut self, c: Counter)
    {
        self.load(c.var);
        do_if!(c.kind != c.unsigned, self.op(Op::Convert(c.unsigned)));
    }

    /// Stop the program when a step that is not a constant is not positive.
    ///
    /// # Arguments
    ///
    /// * `step` - The step.
    /// * `kind` - Its kind.
    fn check_step(&mut self, step: Operand, kind: DataKind)
    {
        ret_if!(let Operand::Const(_) = step);
        let fine = self.code.label();
        self.push(step);
        self.op(Op::Push(Value::default_of(kind)));
        self.op(Op::Compare(CmpOp::Gt));
        self.code.jump_if_true(fine);
        self.op(Op::Trap(TrapCode::StepNotPositive));
        self.code.bind(fine);
    }

    /// Jump to `exit` when the loop variable is past the last
    /// value.
    ///
    /// # Arguments
    ///
    /// * `c` - The loop.
    /// * `up` - `true` when counting up.
    /// * `exit` - The loop exit.
    fn skip_if_past(&mut self, c: Counter, up: bool, exit: Label)
    {
        self.load(c.var);
        self.push(c.to);
        self.op(Op::Compare(tern!(up, CmpOp::Gt, CmpOp::Lt)));
        self.code.jump_if_true(exit);
    }

    /// Move the loop variable one step on and go back to `head`, or jump to
    /// `exit` when one more step would pass the last value. The distance
    /// left is worked out in the unsigned kind with wrapping ops, which give
    /// the true distance even for bounds of each sign, so a step never
    /// moves the variable past the last value.
    ///
    /// # Arguments
    ///
    /// * `c` - The loop.
    /// * `up` - `true` when counting up.
    /// * `head` - The first op of the loop statements.
    /// * `exit` - The loop exit.
    fn step_on(&mut self, c: Counter, up: bool, head: Label, exit: Label)
    {
        tern!(up, self.push_unsigned(c.to, c), self.load_unsigned(c));
        tern!(up, self.load_unsigned(c), self.push_unsigned(c.to, c));
        self.op(Op::Wrap(InfixOp::Sub));
        self.push_unsigned(c.step, c);
        self.op(Op::Compare(CmpOp::Lt));
        self.code.jump_if_true(exit);
        self.update_slot(c.var, |g| {
            g.push(c.step);
            g.op(Op::Wrap(tern!(up, InfixOp::Add, InfixOp::Sub)));
        });
        self.code.jump(head);
    }

    /// Generate a counted loop whose direction is known.
    ///
    /// # Arguments
    ///
    /// * `c` - The loop.
    /// * `up` - `true` when counting up.
    /// * `block` - The loop statements.
    fn known_direction(&mut self, c: Counter, up: bool, block: &[Stmt])
    {
        let head = self.code.label();
        let next = self.code.label();
        let exit = self.code.label();
        self.skip_if_past(c, up, exit);
        self.code.bind(head);
        self.in_loop(LoopLabels { next, exit }, block);
        self.code.bind(next);
        self.step_on(c, up, head, exit);
        self.code.bind(exit);
    }

    /// Generate a counting loop whose direction is known at run time alone:
    /// it counts up when the first value is not above the last one.
    ///
    /// # Arguments
    ///
    /// * `c` - The loop.
    /// * `block` - The loop statements.
    fn runtime_direction(&mut self, c: Counter, block: &[Stmt])
    {
        let dir = Place::Local(self.temp("%dir", DataKind::Bool));
        self.store(dir, |g| {
            g.load(c.var);
            g.push(c.to);
            g.op(Op::Compare(CmpOp::Le));
        });
        let (head, next, exit) =
            (self.code.label(), self.code.label(), self.code.label());
        let (down_test, down_next) = (self.code.label(), self.code.label());
        self.load(dir);
        self.code.jump_if_false(down_test);
        self.skip_if_past(c, true, exit);
        self.code.jump(head);
        self.code.bind(down_test);
        self.skip_if_past(c, false, exit);
        self.code.bind(head);
        self.in_loop(LoopLabels { next, exit }, block);
        self.code.bind(next);
        self.load(dir);
        self.code.jump_if_false(down_next);
        self.step_on(c, true, head, exit);
        self.code.bind(down_next);
        self.step_on(c, false, head, exit);
        self.code.bind(exit);
    }

    /// Generate an expression; its value ends on the stack and its ops get
    /// its source region.
    ///
    /// # Arguments
    ///
    /// * `e` - The expression.
    fn expr(&mut self, e: &Expr)
    {
        let outer = self.code.at(e.span);
        self.expr_ops(e);
        self.code.at(outer);
    }

    /// Generate the ops of an expression.
    ///
    /// # Arguments
    ///
    /// * `e` - The expression.
    fn expr_ops(&mut self, e: &Expr)
    {
        match &e.node
        {
            ExprNode::Const(v) => self.op(Op::Push(*v)),
            ExprNode::Read(place) => self.load(*place),
            ExprNode::Prefix { op, operand } =>
            {
                self.expr(operand);
                self.op(Op::Prefix(*op));
            }
            ExprNode::Infix { op, lhs, rhs } =>
            {
                self.expr(lhs);
                self.expr(rhs);
                self.op(Op::Infix(*op));
            }
            ExprNode::Compare { op, lhs, rhs } if lhs.kind.is_text() =>
            {
                self.expr(lhs);
                self.expr(rhs);
                self.op(Op::TextEq);
                do_if!(*op == CmpOp::Ne, self.op(Op::Prefix(PrefixOp::Not)));
            }
            ExprNode::Compare { op, lhs, rhs } if lhs.kind.is_seq() =>
            {
                self.expr(lhs);
                self.expr(rhs);
                self.op(Op::SeqEq(lhs.kind));
                do_if!(*op == CmpOp::Ne, self.op(Op::Prefix(PrefixOp::Not)));
            }
            ExprNode::Compare { op, lhs, rhs }
                if lhs.kind.is_list() || lhs.kind.is_struct() =>
            {
                self.expr(lhs);
                self.expr(rhs);
                self.op(Op::ListEq(lhs.kind));
                do_if!(*op == CmpOp::Ne, self.op(Op::Prefix(PrefixOp::Not)));
            }
            ExprNode::Compare { op, lhs, rhs } =>
            {
                self.expr(lhs);
                self.expr(rhs);
                self.op(Op::Compare(*op));
            }
            ExprNode::Logic { op, lhs, rhs } => self.logic(*op, lhs, rhs),
            ExprNode::Convert { operand, .. }
                if e.kind.is_seq()
                    && operand.kind.is_list()
                    && is_known(e)
                    && !e.kind.is_box() =>
            {
                self.static_list(e)
            }
            ExprNode::Convert { operand, .. }
                if e.kind.is_seq() && operand.kind.is_list() =>
            {
                self.clone_to_heap(e.kind, operand)
            }
            ExprNode::Own { value, pin } =>
            {
                self.expr(value);
                self.op(Op::Dup);
                self.op(Op::Own(e.kind));
                do_if!(*pin, {
                    self.op(Op::Dup);
                    self.op(Op::Pin);
                });
            }
            ExprNode::Convert { operand, .. }
                if operand.kind.as_object().is_some() && e.kind.is_ptr() =>
            {
                self.expr(operand);
                self.op(Op::ObjToPtr);
            }
            ExprNode::Convert { operand, .. }
                if operand.kind.is_ptr() && e.kind.as_object().is_some() =>
            {
                let slot = self.temp("%object", e.kind);
                self.op(Op::LocalAddr(slot));
                self.expr(operand);
                self.op(Op::PtrToObj);
                self.op(Op::LocalAddr(slot));
            }
            ExprNode::Convert { operand, .. } =>
            {
                self.expr(operand);
                let words = e.kind.is_fn()
                    && (operand.kind.is_fn() || operand.kind.is_address());
                let same = operand.kind == e.kind || e.kind.is_aggregate() || words;
                do_if!(!same, self.op(Op::Convert(e.kind)));
                // A plain list of u8s becomes text once its UTF-8 is checked.
                do_if!(
                    e.kind.is_text() && operand.kind.is_seq(),
                    self.op(Op::CheckUtf8)
                );
            }
            ExprNode::Call { func, args, .. } => self.call(Target::Fn(*func), args),
            ExprNode::Spawn { func, args, .. } =>
            {
                do_for!(a in args, self.expr(a));
                self.op(Op::Spawn(*func));
            }
            ExprNode::Wait(thread) =>
            {
                let slot = e.kind.is_aggregate();
                let slot = slot.then(|| Op::LocalAddr(self.temp("%ret", e.kind)));
                self.wait_into(slot, thread, e.kind);
            }
            ExprNode::MakePipe(room) => self.op(Op::PipeNew(*room)),
            ExprNode::RingStat(n) => self.op(Op::RingStat(*n)),
            ExprNode::Receive(pipe) =>
            {
                let slot = Op::LocalAddr(self.temp("%ret", e.kind));
                self.receive_into(slot, pipe, e.kind);
            }
            ExprNode::CallValue { callee, args } =>
            {
                self.call(Target::Value(callee), args)
            }
            ExprNode::FnAddr { func, .. } => self.op(Op::FnAddr(*func)),
            ExprNode::CField { .. } if e.kind.is_aggregate() =>
            {
                let slot = self.temp("%c", e.kind);
                self.c_field_at(Op::LocalAddr(slot), e);
            }
            ExprNode::CField { base, offset } =>
            {
                self.expr(base);
                self.op(Op::CLoad { kind: e.kind, offset: *offset });
            }
            ExprNode::Closure { func, record, .. } =>
            {
                self.expr(record);
                let kind = record.kind.pointee().expect("a record address");
                self.op(Op::Closure { func: *func, record: kind });
            }
            ExprNode::Host { func, args } =>
            {
                let slot = self.temp("%host", e.kind);
                self.host(Op::LocalAddr(slot), *func, args);
                do_if!(!e.kind.is_aggregate(), self.op(Op::Load(e.kind)));
            }
            ExprNode::Foreign { func, args } =>
            {
                let slot = e.kind.is_aggregate().then(|| self.temp("%ffi", e.kind));
                self.foreign(slot.map(Op::LocalAddr), *func, args);
            }
            ExprNode::AddrOf(place) => self.addr_of(*place),
            ExprNode::AtomicCas { addr, expected, new } =>
            {
                self.expr(addr);
                self.expr(expected);
                self.expr(new);
                self.op(Op::AtomicCas(e.kind));
            }
            ExprNode::Load { addr } | ExprNode::AtomicLoad { addr } =>
            {
                self.expr(addr);
                do_if!(!e.kind.is_aggregate(), self.op(Op::Load(e.kind)));
            }
            ExprNode::Take { addr } if e.kind.is_aggregate() =>
            {
                self.take_list(e.kind, addr)
            }
            ExprNode::Take { addr } =>
            {
                self.expr(addr);
                self.op(Op::Take(e.kind));
            }
            ExprNode::Dup { value, lent, deep } =>
            {
                self.dup_value(e.kind, value, *lent, *deep)
            }
            ExprNode::Lend { operand } => self.expr(operand),
            ExprNode::PtrAdd { base, offset } =>
            {
                self.expr(base);
                self.expr(offset);
                self.op(Op::PtrAdd(self.stride(base.kind)));
            }
            ExprNode::PtrSub { lhs, rhs } =>
            {
                self.expr(lhs);
                self.expr(rhs);
                self.op(Op::PtrSub(self.stride(lhs.kind)));
            }
            ExprNode::SizeOf(kind) => self.size_of(*kind),
            ExprNode::List(cells) => self.spill_list(e.kind, Some(cells)),
            ExprNode::BlankList => self.spill_list(e.kind, None),
            ExprNode::Repeat { .. } =>
            {
                unreachable!("`emit` spells each repeated cell out")
            }
            ExprNode::CellAddr { list, index, len: None, first: 0, checked: true } =>
            {
                // A cell proved in range steps from the first cell of the
                // slice, which its first word holds, with no check.
                self.expr(list);
                self.op(Op::Load(e.kind));
                self.expr(index);
                self.op(Op::PtrAdd(self.stride(e.kind)));
            }
            // The fields of an object sit in cell 0 of its box, which holds
            // none when the object is the zero word.
            ExprNode::CellAddr { list, index, len: None, .. }
                if list.kind.as_object().is_some() =>
            {
                self.expr(list);
                self.expr(index);
                self.op(Op::ObjectCell { stride: self.stride(e.kind) });
            }
            ExprNode::CellAddr { list, index, len: None, first, .. } =>
            {
                self.expr(list);
                self.expr(index);
                self.op(Op::SliceCell { stride: self.stride(e.kind), first: *first });
            }
            ExprNode::CellAddr { list, index, len: Some(len), first, checked } =>
            {
                self.cell_addr(e, list, index, (*len, *first), *checked)
            }
            ExprNode::MakeSlice { .. } =>
            {
                let slot = self.temp("%slice", e.kind);
                self.make_slice(Op::LocalAddr(slot), e)
            }
            ExprNode::Text(_) | ExprNode::Format(_) =>
            {
                let slot = self.temp("%text", e.kind);
                self.text_at(Op::LocalAddr(slot), e)
            }
            ExprNode::RowFind { table, index } =>
            {
                self.expr(table);
                let fresh = self.index_addr(index);
                self.op(Op::RowFind(table.kind));
                do_if!(let Some((slot, kind)) = fresh, self.drop_local(slot, kind));
            }
            ExprNode::Chars { text, index, first, octet } =>
            {
                let fresh = self.read_operand(text);
                do_if!(let Some(i) = index, self.expr(i));
                let at = tern!(*octet, Op::CharAtOctet, Op::CharAt { first: *first });
                self.op(tern!(index.is_some(), at, Op::CharCount));
                do_if!(let Some((slot, kind)) = fresh, self.drop_local(slot, kind));
            }
            ExprNode::FieldAddr { base, offset, .. } =>
            {
                self.expr(base);
                self.op(Op::Push(usize_value(
                    u128::from(*offset),
                    self.shared.platform,
                )));
                self.op(Op::PtrAdd(1));
            }
        }
    }

    /// Move a list or a struct out of the place at an address: its octets go
    /// to a slot of their own, the place is zeroed, which leaves the zero word
    /// in each owner cell or field, and the address of the new slot is
    /// pushed. The address is worked out once and kept in a slot of its
    /// own, so the source is read once.
    ///
    /// # Arguments
    ///
    /// * `kind` - The list or struct kind.
    /// * `addr` - The address of the place.
    fn take_list(&mut self, kind: DataKind, addr: &Expr)
    {
        let at = Place::Local(self.temp("%at", addr.kind));
        self.store(at, |g| g.expr(addr));
        let slot = self.temp("%list", kind);
        self.op(Op::LocalAddr(slot));
        self.load(at);
        self.op(Op::Blit(kind));
        self.load(at);
        self.op(Op::Zero(kind));
        self.op(Op::LocalAddr(slot));
    }

    /// Push the size of a kind in octets, a `usize`.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind.
    fn size_of(&mut self, kind: DataKind)
    {
        let platform = self.shared.platform;
        let size = u128::from(kind.size(platform));
        self.op(Op::Push(Value::int(int_kind(DataKind::USIZE), size, platform)));
    }

    /// Generate `and` or `or`; the right operand runs just when needed.
    ///
    /// # Arguments
    ///
    /// * `op` - The operator.
    /// * `lhs` - The left operand.
    /// * `rhs` - The right operand.
    fn logic(&mut self, op: LogicOp, lhs: &Expr, rhs: &Expr)
    {
        let and = op == LogicOp::And;
        let short = self.code.label();
        let end = self.code.label();
        self.expr(lhs);
        tern!(and, self.code.jump_if_false(short), self.code.jump_if_true(short));
        self.expr(rhs);
        self.code.jump(end);
        self.code.bind(short);
        self.op(Op::Push(Value::Bool(!and)));
        self.code.bind(end);
    }

    /// Move the cells of a counted list to a heap block, and push the address
    /// of a slot that holds the plain list of them.
    ///
    /// # Arguments
    ///
    /// * `kind` - The plain list kind.
    /// * `value` - The counted list, a value of its own.
    fn clone_to_heap(&mut self, kind: DataKind, value: &Expr)
    {
        let slot = self.temp("%own", kind);
        self.op(Op::LocalAddr(slot));
        self.expr(value);
        self.op(Op::ToHeap(value.kind));
        self.op(Op::LocalAddr(slot));
    }

    /// Point a slot of its own at a static list made from a list literal of
    /// known cells, and push the address of the slot: no heap block until the
    /// first edit. A set fills its slot with no such slot
    /// ([`Self::fill_list`]).
    ///
    /// # Arguments
    ///
    /// * `e` - The plain list made from the literal.
    fn static_list(&mut self, e: &Expr)
    {
        extract!(Some(s) = self.static_plain(e), "a static list is known");
        let slot = self.temp("%own", e.kind);
        self.op(Op::LocalAddr(slot));
        self.op(Op::StaticSeq(s));
    }

    /// Duplicate a value that holds text into a slot of its own: blit the
    /// value, then give each text in the duplicate a block of its own, or,
    /// for a value lent to a parameter, a room of 0. The address of the slot
    /// is left on the stack.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind of the value.
    /// * `value` - The read of the value.
    /// * `lent` - Whether the value is lent to a parameter for one call.
    /// * `deep` - Whether each object it reaches gets a duplicate of its own.
    fn dup_value(&mut self, kind: DataKind, value: &Expr, lent: bool, deep: bool)
    {
        let slot = self.temp("%dup", kind);
        self.op(Op::LocalAddr(slot));
        self.expr(value);
        // A function value is one word on the stack, not an address.
        let word = !kind.is_aggregate();
        self.op(tern!(word, Op::Store(kind), Op::Blit(kind)));
        // The counted blocks inside the duplicate each count one more holder; a
        // value with none needs no step.
        let share = tern!(lent, Op::LendSeqs(kind), Op::DupSeqs(kind));
        if kind.holds_text()
        {
            self.op(Op::LocalAddr(slot));
            self.op(tern!(deep, Op::DeepSeqs(kind), share));
        }
        self.op(Op::LocalAddr(slot));
        do_if!(word, self.op(Op::Load(kind)));
    }

    /// Generate a call: the arguments in order, then the call. A list or
    /// struct result gets a slot of its own in the caller.
    ///
    /// # Arguments
    ///
    /// * `target` - What the call runs.
    /// * `args` - The arguments.
    fn call(&mut self, target: Target, args: &[Expr])
    {
        let ret = self.ret_of(target).filter(|k| k.is_aggregate());
        let slot = ret.map(|kind| Op::LocalAddr(self.temp("%ret", kind)));
        self.call_into(slot, target, args);
    }

    /// Generate a call whose result is dropped; a result that holds text
    /// goes to a slot that is dropped after the call.
    ///
    /// # Arguments
    ///
    /// * `target` - What the call runs.
    /// * `args` - The arguments.
    fn call_stmt(&mut self, target: Target, args: &[Expr])
    {
        let ret = self.ret_of(target);
        // A function value is one word on the stack: it goes to a slot that
        // is dropped, so a closure frees its record.
        if let Some(kind) = ret.filter(|k| k.is_fn())
        {
            let n = self.temp("%ret", kind);
            self.op(Op::LocalAddr(n));
            self.call(target, args);
            self.op(Op::Store(kind));
            return self.drop_local(n, kind);
        }
        let held = ret.filter(|k| k.holds_text());
        let slot = held.map(|kind| (self.temp("%ret", kind), kind));
        let into = slot.map(|(n, _)| Op::LocalAddr(n));
        tern!(
            slot.is_some(),
            self.call_into(into, target, args),
            self.call(target, args)
        );
        do_if!(ret.is_some(), self.op(Op::Pop));
        do_if!(let Some((n, kind)) = slot, self.drop_local(n, kind));
    }

    /// Generate a wait for a thread: a list or struct result goes to a slot,
    /// whose address remains on the stack.
    ///
    /// # Arguments
    ///
    /// * `slot` - The op that pushes the address of the slot, for a list or
    ///   struct result.
    /// * `thread` - The thread.
    /// * `kind` - The result kind.
    fn wait_into(&mut self, slot: Option<Op>, thread: &Expr, kind: DataKind)
    {
        do_if!(let Some(op) = slot, self.op(op));
        self.expr(thread);
        self.op(Op::Wait(Some(kind)));
    }

    /// Generate a receive from a channel: the optional goes to a slot, whose
    /// address remains on the stack.
    ///
    /// # Arguments
    ///
    /// * `slot` - The op that pushes the address of the slot.
    /// * `pipe` - The channel.
    /// * `kind` - The optional kind.
    fn receive_into(&mut self, slot: Op, pipe: &Expr, kind: DataKind)
    {
        let carried = kind.optional_data().expect("a receive gives an optional");
        self.op(slot);
        self.expr(pipe);
        self.op(Op::PipeReceive(carried));
    }

    /// Generate a wait for a thread whose result is dropped: the result goes
    /// to a slot that is dropped after the wait.
    ///
    /// # Arguments
    ///
    /// * `thread` - The thread.
    /// * `kind` - The result kind, or `None` for a thread that gives nothing.
    fn wait_stmt(&mut self, thread: &Expr, kind: Option<DataKind>)
    {
        let Some(kind) = kind
        else
        {
            self.expr(thread);
            return self.op(Op::Wait(None));
        };
        let n = self.temp("%ret", kind);
        let at = Op::LocalAddr(n);
        let block = kind.is_aggregate();
        do_if!(!block, self.op(at));
        self.wait_into(block.then_some(at), thread, kind);
        self.op(tern!(block, Op::Pop, Op::Store(kind)));
        self.drop_local(n, kind);
    }

    /// The result kind of what a call runs.
    ///
    /// # Arguments
    ///
    /// * `target` - What the call runs.
    ///
    /// # Returns
    ///
    /// The kind, or `None` for a function with no result.
    fn ret_of(&self, target: Target) -> Option<DataKind>
    {
        match target
        {
            Target::Fn(func) => self.shared.rets[func as usize],
            Target::Value(callee) => callee.kind.as_fn().and_then(|f| fn_shape(f).1),
        }
    }

    /// Generate a call whose list or struct result goes to a slot. A call
    /// through a function value reads the value first, then runs the
    /// arguments, left to right as the call is written.
    ///
    /// # Arguments
    ///
    /// * `slot` - The op that pushes the address of the slot, for a list or
    ///   struct result.
    /// * `target` - What the call runs.
    /// * `args` - The arguments.
    fn call_into(&mut self, slot: Option<Op>, target: Target, args: &[Expr])
    {
        do_if!(let Some(op) = slot, self.op(op));
        do_if!(let Target::Value(callee) = target, self.expr(callee));
        do_for!(a in args, self.expr(a));
        // Each argument is one stack value: a scalar, or the address of a
        // list or a struct.
        let count = u32::try_from(args.len()).unwrap_or(u32::MAX);
        self.op(
            tern!(let Target::Fn(func) = target, Op::Call(func), Op::CallValue(count)),
        );
    }

    /// Serve a host function with its result going to a slot; the address of
    /// the slot remains on the stack.
    ///
    /// # Arguments
    ///
    /// * `slot` - The op that pushes the address of the slot.
    /// * `func` - The host function.
    /// * `args` - The borrowed address of each parameter.
    fn host(&mut self, slot: Op, func: HostFn, args: &[Expr])
    {
        self.op(slot);
        do_for!(a in args, self.expr(a));
        self.op(Op::Host(func));
    }

    /// Call a C function; a struct result goes to a slot, whose address
    /// remains on the stack.
    ///
    /// # Arguments
    ///
    /// * `slot` - The op that pushes the address of the slot, for a struct
    ///   result.
    /// * `func` - Index into the C functions of the module.
    /// * `args` - The value of each parameter.
    fn foreign(&mut self, slot: Option<Op>, func: u32, args: &[Expr])
    {
        do_if!(let Some(op) = slot, self.op(op));
        do_for!(a in args, self.expr(a));
        let fixed = self.shared.foreign[func as usize].params.len();
        let extra: Vec<DataKind> = args.iter().skip(fixed).map(|a| a.kind).collect();
        let call = ForeignCall::builder().func(func).extra(extra).build();
        let calls = &mut self.shared.foreign_calls;
        let known = calls.iter().position(|c| *c == call);
        let index = known.unwrap_or(calls.len());
        do_if!(known.is_none(), calls.push(call));
        self.op(Op::Foreign(index as u32));
    }

    /// Call a C function and drop its result: a struct result goes to a
    /// slot whose address is dropped, another result is popped.
    ///
    /// # Arguments
    ///
    /// * `func` - Index into the C functions of the module.
    /// * `args` - The value of each parameter and other value.
    fn foreign_stmt(&mut self, func: u32, args: &[Expr])
    {
        let ret = self.shared.foreign[func as usize].ret;
        let blob = ret.filter(|k| k.is_aggregate());
        let slot = blob.map(|kind| Op::LocalAddr(self.temp("%ffi", kind)));
        self.foreign(slot, func, args);
        do_if!(ret.is_some(), self.op(Op::Pop));
    }

    /// Push the value a function gives back. A list or struct local is not
    /// moved out first, since its frame ends with the return. In place, a
    /// literal or the result of a call is built in the caller's slot.
    ///
    /// # Arguments
    ///
    /// * `e` - The value.
    fn result(&mut self, e: &Expr)
    {
        ret_if!(!e.kind.is_aggregate(), self.expr(e));
        ret_if!(let Some(n) = local_given(e), self.addr_of(Place::Local(n)));
        let in_place = self.shared.results == ResultMode::InPlace;
        match &e.node
        {
            ExprNode::List(cells) if in_place =>
            {
                self.build_list(Op::ResultAddr, e.kind, Some(cells))
            }
            ExprNode::BlankList if in_place =>
            {
                self.build_list(Op::ResultAddr, e.kind, None)
            }
            ExprNode::Call { func, args, .. } if in_place =>
            {
                self.call_into(Some(Op::ResultAddr), Target::Fn(*func), args)
            }
            ExprNode::CallValue { callee, args } if in_place =>
            {
                self.call_into(Some(Op::ResultAddr), Target::Value(callee), args)
            }
            _ => self.expr(e),
        }
    }
}

/// What a call runs: a function of the module, or the function a value
/// holds.
#[derive(Clone, Copy)]
enum Target<'e>
{
    /// The function at this index.
    Fn(u32),
    /// The function value, of a function kind.
    Value(&'e Expr),
}
/// The local a value reads or moves out of.
///
/// # Arguments
///
/// * `e` - The value.
///
/// # Returns
///
/// The local slot, or `None` for each other value.
fn local_given(e: &Expr) -> Option<u32>
{
    match &e.node
    {
        ExprNode::Read(Place::Local(n)) => Some(*n),
        ExprNode::Take { addr } =>
        {
            tern!(let ExprNode::AddrOf(Place::Local(n)) = addr.node, Some(n), None)
        }
        _ => None,
    }
}

/// The local that each return of a function with a list or struct result
/// gives back, so it can live in the caller's slot. A parameter does not
/// count: the caller fills it.
///
/// # Arguments
///
/// * `f` - The function.
///
/// # Returns
///
/// The local slot, or `None`.
fn given_back(f: &ir::Func) -> Option<u32>
{
    ret_if!(!f.ret.is_some_and(DataKind::is_aggregate), None);
    let mut given = Vec::new();
    each_stmt(&f.block, &mut |s| {
        do_if!(let Stmt::Return { value, .. } = s, given.push(value.as_ref().and_then(local_given)));
    });
    let first = given.first().copied().flatten()?;
    let same = given.iter().all(|g| *g == Some(first));
    (same && first >= f.params).then_some(first)
}

/// Whether statements end in a jump, so no op after them runs.
///
/// # Arguments
///
/// * `stmts` - The statements.
///
/// # Returns
///
/// `true` when the last one is a return, `break` or `continue`.
fn ends_in_jump(stmts: &[Stmt]) -> bool
{
    let last = stmts.last();
    matches!(
        last,
        Some(Stmt::Return { .. } | Stmt::Break { .. } | Stmt::Continue { .. })
    )
}

/// The kind of the pointer kept at an address.
///
/// # Arguments
///
/// * `at` - The address, of a pointer to a pointer.
///
/// # Returns
///
/// The pointer kind.
fn held_kind(at: &Expr) -> DataKind
{
    extract!(Some(kind) = at.kind.pointee(), "a heap destination holds a pointer");
    kind
}

/// Whether a value reads nothing that a write to a slot could change, so the
/// slot can be built in place while the value runs: constants, sizes, blank
/// values, reads of and moves out of other slots, and operators and literals
/// over these. A load, a call or a cell can reach the slot through an
/// address, so each counts as reading it.
///
/// # Arguments
///
/// * `e` - The value.
/// * `place` - The slot.
///
/// # Returns
///
/// `true` when the value stands apart from the slot.
fn apart_from(e: &Expr, place: Place) -> bool
{
    match &e.node
    {
        ExprNode::Const(_) | ExprNode::SizeOf(_) | ExprNode::BlankList => true,
        ExprNode::Read(p) => *p != place,
        ExprNode::Take { addr } =>
        {
            matches!(addr.node, ExprNode::AddrOf(p) if p != place)
        }
        ExprNode::Prefix { operand, .. } | ExprNode::Convert { operand, .. } =>
        {
            apart_from(operand, place)
        }
        ExprNode::Infix { lhs, rhs, .. }
        | ExprNode::Compare { lhs, rhs, .. }
        | ExprNode::Logic { lhs, rhs, .. } =>
        {
            apart_from(lhs, place) && apart_from(rhs, place)
        }
        ExprNode::List(cells) => cells.iter().all(|c| apart_from(c, place)),
        _ => false,
    }
}

/// A `usize` constant.
///
/// # Arguments
///
/// * `n` - The number.
/// * `platform` - Bit count of the platform-sized kinds.
///
/// # Returns
///
/// The value.
fn usize_value(n: u128, platform: u16) -> Value
{
    Value::int(int_kind(DataKind::USIZE), n, platform)
}

/// The integer kind of an integer data kind.
///
/// # Arguments
///
/// * `kind` - The data kind, an integer kind.
///
/// # Returns
///
/// The integer kind.
fn int_kind(kind: DataKind) -> IntKind
{
    extract!(Some(int) = kind.int_kind(), "the kind is an integer kind");
    int
}

/// The unsigned integer kind of the same width.
///
/// # Arguments
///
/// * `kind` - The data kind, an integer kind.
///
/// # Returns
///
/// The unsigned kind.
fn unsigned_of(kind: DataKind) -> DataKind
{
    let int = int_kind(kind);
    DataKind::Int(IntKind::new(false, int.width))
}

/// A value as storage holds it: a value labelled with an enumeration kind,
/// which a print keeps to write the name of the member, is read as its
/// value kind.
///
/// # Arguments
///
/// * `e` - The value.
///
/// # Returns
///
/// The value with the kind storage holds.
fn stored(e: &Expr) -> Expr
{
    let mut e = e.clone();
    e.kind = e.kind.repr();
    e
}
