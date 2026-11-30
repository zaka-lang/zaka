use std::fmt;

use bon::Builder;
use serde::Deserialize;
use serde::Serialize;
use strum::IntoStaticStr;
use zakac_ast::target::Target;
use zakac_borrow_checker::options::OverflowMode;
use zakac_ir_builder::ir::CmpOp;
pub use zakac_ir_builder::ir::ForeignFn;
use zakac_ir_builder::ir::HaltCause;
pub use zakac_ir_builder::ir::Host;
use zakac_ir_builder::ir::InfixOp;
use zakac_ir_builder::ir::PrefixOp;
use zakac_ir_builder::ir::RingsAct;
use zakac_ir_builder::value::Value;
use zakac_semcheck::host::HostFn;
use zakac_semcheck::kind::DataKind;
use zakac_span::span::Span;

/// A program as stack machine ops for the Zaka VM.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Builder)]
pub struct Module
{
    /// Bit count of the platform-sized integer kinds.
    pub platform_bits: u16,
    /// The target the program was settled for, when it depends on one: the
    /// VM refuses to run it on another OS or CPU.
    #[serde(default)]
    pub built_for: Option<Target>,
    /// The global slots.
    #[builder(default)]
    pub globals: Vec<Slot>,
    /// The static texts, each once: string literals, templates whose template
    /// slots folded, and printed text. [`Op::PrintText`] and [`Op::Text`]
    /// name them with an index; the VM puts each in a frozen static block.
    #[builder(default)]
    pub texts: Vec<String>,
    /// The static lists: list literals whose cells are known at compile
    /// time, each in a frozen static block. [`Op::StaticSeq`] and
    /// [`Op::SeqAddr`] name one with its index; a list cell names an earlier
    /// one.
    #[builder(default)]
    #[serde(default)]
    pub seqs: Vec<StaticSeq>,
    /// The pieces of each text built when the program runs; [`Op::Format`]
    /// names one with its index.
    #[builder(default)]
    #[serde(default)]
    pub formats: Vec<Vec<FmtArg>>,
    /// The functions in source order, then the main function.
    #[builder(default)]
    pub funcs: Vec<Func>,
    /// Index of the main function in `funcs`.
    pub main: u32,
    /// What integer arithmetic does with a result outside its kind: wrap
    /// around, or stop the program.
    #[builder(default)]
    #[serde(default)]
    pub overflow: OverflowMode,
    /// The globals that link the start block to the host, with their IR
    /// indices.
    #[builder(default)]
    #[serde(default)]
    pub host: Host,
    /// The C functions the program calls.
    #[builder(default)]
    #[serde(default)]
    pub foreign: Vec<ForeignFn>,
    /// Each call of a C function with the kinds of its other values;
    /// [`Op::Foreign`] names one with its index.
    #[builder(default)]
    #[serde(default)]
    pub foreign_calls: Vec<ForeignCall>,
}

/// A call of a C function: which one, and the kind of each value it gives
/// past the parameters, for a C function that takes other values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Builder)]
pub struct ForeignCall
{
    /// Index into [`Module::foreign`].
    pub func: u32,
    /// The kind of each other value, in order, as C promotes it.
    #[builder(default)]
    pub extra: Vec<DataKind>,
}

impl Module
{
    /// Leave out the source region of each op, as a release build does: a
    /// stop then names the function and the op, not the line.
    pub fn strip_debug(&mut self) { self.map_spans(&|_| Span::PLACEHOLDER); }

    /// Move the source region of each op.
    ///
    /// # Arguments
    ///
    /// * `f` - Maps a region to its new place.
    pub fn map_spans(&mut self, f: &impl Fn(Span) -> Span)
    {
        let spans = self.funcs.iter_mut().flat_map(|func| func.spans.iter_mut());
        spans.for_each(|s| *s = f(*s));
    }
}

/// A named slot of one data kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Builder)]
pub struct Slot
{
    /// The source name, or a `%` name for a slot the generator added.
    #[builder(into)]
    pub name: String,
    /// The data kind.
    pub kind: DataKind,
}

/// A function.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Builder)]
pub struct Func
{
    /// The source name.
    #[builder(into)]
    pub name: String,
    /// The number of parameters; `locals[..params]` hold them.
    pub params: u32,
    /// The result kind, if the function has one.
    pub ret: Option<DataKind>,
    /// Parameters, source locals, then slots the generator added.
    #[builder(default)]
    pub locals: Vec<Slot>,
    /// The ops.
    #[builder(default)]
    pub code: Vec<Op>,
    /// The source region of each op, parallel to `code`; a placeholder for an
    /// op with no source.
    #[builder(default)]
    pub spans: Vec<Span>,
}

/// The reason a [`Op::Trap`] stops the program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[derive(IntoStaticStr)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum TrapCode
{
    /// A counted loop step is zero or negative.
    StepNotPositive,
}

/// How [`Op::MakeSlice`] finds the cells of its source and checks the range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SliceSource
{
    /// The address of a list of this count of cells, or of its first cell.
    List(u32),
    /// The address of a list whose range is known to fit, so no check runs.
    Checked,
    /// The address of a slice: its first word is where the cells start, its
    /// second word their count.
    Slice,
    /// A pointer into a heap block; the VM checks the range against the
    /// block.
    Block,
}

/// A list literal whose cells are known at compile time. The VM puts its
/// cells in a frozen static block before the program starts. A plain list
/// made from it points there with a room of 0, and a counted list copies
/// the cells into its own slot with one blit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Builder)]
pub struct StaticSeq
{
    /// The list kind: a plain list, or the counted list that copies it.
    pub kind: DataKind,
    /// The cells, in order.
    pub cells: Vec<StaticCell>,
}

/// One cell of a [`StaticSeq`], or one part of such a cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaticCell
{
    /// A number, a character, a true/false value or an address.
    Value(Value),
    /// Text: the static text of this index, with room 0.
    Text(u32),
    /// A plain list: the static list of this index, with room 0.
    Seq(u32),
    /// A counted list or a struct: its cells or fields, in order.
    Parts(Vec<StaticCell>),
    /// The default of its kind: each octet 0.
    Blank,
}

/// A piece of text built when the program runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FmtArg
{
    /// A static text, with its index.
    Text(u32),
    /// A value of this kind from the stack, written as a print writes it: a
    /// list, a struct or text as its address, each other kind as itself.
    Value(DataKind),
}

/// A stack machine op. Ops that work on values read the kind from their
/// operands; the stack holds kinded values.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, IntoStaticStr)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum Op
{
    /// Push a constant.
    Push(Value),
    /// Push the address of the block of a local slot of the running call.
    LocalAddr(u32),
    /// Push the address a local slot of the running call holds: the
    /// caller's list or struct, for a parameter the function reads in place.
    LocalRef(u32),
    /// Push the address of the block of a global slot.
    GlobalAddr(u32),
    /// Pop one value, push the result of a prefix operator.
    Prefix(PrefixOp),
    /// Pop the right then the left operand, push the result.
    Infix(InfixOp),
    /// Pop the right then the left operand, push a boolean.
    Compare(CmpOp),
    /// Pop the right then the left operand, push the result wrapped to its
    /// kind, whatever the overflow mode: the generator uses it where it
    /// counts on two's complement arithmetic, as a counted loop does.
    Wrap(InfixOp),
    /// Pop a value, push it converted to this kind.
    Convert(DataKind),
    /// Go to the op at this index of the function.
    Jump(u32),
    /// Pop a boolean; go to the op at this index when it is false.
    JumpIfFalse(u32),
    /// Pop a boolean; go to the op at this index when it is true.
    JumpIfTrue(u32),
    /// Pop an integer, the row: the bits of its width as an unsigned number.
    /// The `jump` ops of the table follow, this count of them; a row below
    /// the count goes to the op of the `jump` at that row, a larger one to
    /// the op right after the table.
    JumpTable(u32),
    /// Call the function at this index of [`Module::funcs`]; the arguments
    /// are on the stack, the last one on top. For a list or struct result,
    /// the address of the caller's slot for it sits under the arguments.
    Call(u32),
    /// Push the function value that calls the function at this index of
    /// [`Module::funcs`]: one word, the index plus one, so 0 is the zero word.
    FnAddr(u32),
    /// Call the function a function value holds, as [`Op::Call`] does: the
    /// value sits under the count of arguments, since it is read before them,
    /// and leaves the stack. A value of 0, the zero word, stops the program. A
    /// closure calls the thunk its record names, with the address of the
    /// record as one more argument, the last.
    CallValue(u32),
    /// Pop the address of a closure record of the kind `record`, move the
    /// record to a new heap block, leaving zeros behind, write the function
    /// value of the thunk at index `func` of [`Module::funcs`] in its first
    /// word, and push the address of the block as the closure. Function
    /// numbers lie below the first address, so the value tells a closure
    /// from a function; a closure lent to a call has its lowest bit set.
    Closure
    {
        /// The thunk.
        func: u32,
        /// The kind of the record.
        record: DataKind,
    },
    /// Serve a function of the host: pop the borrowed address of each of
    /// its parameters, the last on top, with the address of the slot for its
    /// result under them; write the result there and leave the address.
    Host(HostFn),
    /// Make the C call at this index of [`Module::foreign_calls`]: pop the
    /// value of each of its parameters and other values, the last on top,
    /// the address of the value for a struct or text. For a struct result, the
    /// address of the slot for it sits under them; C writes the result
    /// there and the address remains. Another result is pushed.
    Foreign(u32),
    /// Leave the function. A function with a result leaves it on the stack.
    /// A list or struct result is the address of a value: unless it is
    /// the caller's slot itself, it is duplicated there, and the address of
    /// the slot remains.
    Ret,
    /// Pop a value and write it with a line break.
    Print,
    /// Write a pooled text with a line break.
    PrintText(u32),
    /// Drop the top value.
    Pop,
    /// Stop the program with an error.
    Trap(TrapCode),
    /// Pop an address, push the value of this kind at it.
    Load(DataKind),
    /// Pop a value of this kind, then an address; write the value there.
    Store(DataKind),
    /// Pop an address; push the value of this kind at it and leave the
    /// default of the kind there, the zero word for an owner.
    Take(DataKind),
    /// Pop an integer count, then an address; push the address moved that
    /// count of elements of this stride forward.
    PtrAdd(u32),
    /// Pop two addresses; push the element count between them, an `isize`,
    /// for elements of this stride.
    PtrSub(u32),
    /// Pop an element count; push the address of a new heap block for that
    /// count of elements of this stride, or null when none is left.
    Alloc(u32),
    /// Pop an element count, then the address of a heap block; push the
    /// address of the block resized to hold that count of elements of this
    /// stride.
    Realloc(u32),
    /// Pop the address of a heap block and release it.
    Free,
    /// Pop a function value of this kind and give C leave to call it after
    /// the call that gave it: the VM holds a count of its record until the
    /// leave ends. A function with no captures needs no leave.
    CLeave(DataKind),
    /// Pop a function value and end the leave `c_leave` gave it: a later
    /// call from C stops the program. A value with no leave is left alone.
    CRevoke,
    /// Pop the address of a struct C keeps and read the field at this
    /// offset: push a number or a boolean as it is. For a counted list, or
    /// an optional of text, pop the address of a block under it,
    /// write the cells, or the string the field's `char *` points at, copied
    /// (the optional with no data for NULL), there, and push the address of the
    /// block.
    CLoad
    {
        /// The kind of the field.
        kind: DataKind,
        /// The offset of the field, in octets.
        offset: u32,
    },
    /// Pop a value, then the address of a struct C keeps, and write the value
    /// in the field at this offset: a number or a boolean as it is, a counted
    /// list from the block whose address is the value.
    CStore
    {
        /// The kind of the field.
        kind: DataKind,
        /// The offset of the field, in octets.
        offset: u32,
    },
    /// Pop a destination address, a cell count, then a source address;
    /// write that count of cells of this stride from the source to the
    /// destination. Stop the program when the two ranges overlap.
    MemBlit(u32),
    /// As [`Op::MemBlit`], but the two ranges can overlap: the source is
    /// read in full before the destination is written.
    MemMove(u32),
    /// Pop a cell count, a value of this kind, then an address; write the
    /// value to that count of cells from the address on.
    MemFill(DataKind),
    /// Push the top value a second time.
    Dup,
    /// Pop a cell number; stop the program when it is outside the list,
    /// else push it counted from 0.
    Index
    {
        /// The number of cells.
        len: u32,
        /// The number of the first cell: 0 or 1.
        first: u8,
    },
    /// Pop a source address, then a destination address; duplicate a value of
    /// this kind, such as a whole list, from the source to the destination.
    Blit(DataKind),
    /// Pop an address; set the octets of a value of this kind there to
    /// zero.
    Zero(DataKind),
    /// Pop the addresses of two lists or two structs of this kind, the right
    /// one first; push whether each cell or field of one equals the cell or
    /// field of the other.
    ListEq(DataKind),
    /// Pop the address of a list or a struct of this kind; write its cells or
    /// fields and a line break.
    PrintList(DataKind),
    /// Pop a member of this enumeration; write it as `<stem>များထဲမှ
    /// <member>` and a line break. A function value of this function kind is
    /// written so too, as `<name> ဟူသော လုပ်ဆောင်ချက်` or the zero word.
    PrintEnum(DataKind),
    /// Stop the run for a failure the program did not handle. With a kind,
    /// pop a value of it first, or the address of one for a list, a struct or
    /// text, which the trap shows.
    Halt
    {
        /// The reason the run stops.
        cause: HaltCause,
        /// The kind of the value to show, when there is one.
        kind: Option<DataKind>,
    },
    /// Work of the ring collector: run it now, pause it, resume it, or pop a
    /// `usize` and make it the octets in the buffer that run a collection.
    Rings(RingsAct),
    /// Push one stat of the ring collector, for its field in the struct of the
    /// core: a `ကိန်းပြည့်`, or for 4 a `မှန်မှားတန်ဖိုး`.
    RingStat(u8),
    /// Start a thread that calls the function at this index, its arguments on
    /// the stack as [`Op::Call`] takes them, and push the `usize` that names
    /// the thread. The thread runs in its own turns, from its own stack.
    Spawn(u32),
    /// Pop a `usize` that names a thread and wait for its end: the thread's
    /// result of this kind is pushed, or goes to the slot under the name
    /// for a list or struct result, whose address remains. A thread that
    /// stopped at a trap stops the waiter too.
    Wait(Option<DataKind>),
    /// Push the `usize` that names a new channel: with the most values that
    /// wait in it, or with no limit.
    PipeNew(Option<u32>),
    /// Pop the address of a value of this kind and the `usize` that names a
    /// channel, and move the value into the channel, leaving the default of
    /// the kind in its place. The send waits while the channel is full; a
    /// closed channel stops the program.
    PipeSend(DataKind),
    /// Pop the `usize` that names a channel, and write its next value, of
    /// this kind, as an optional to the slot under it, whose address remains:
    /// it waits while the channel is open and holds none, and writes no data
    /// once it is closed and drained.
    PipeReceive(DataKind),
    /// Pop the `usize` that names a channel and close it; a second close
    /// stops the program.
    PipeClose,
    /// Pop a `usize` count of milliseconds: the thread sleeps that long, and
    /// the other threads go on.
    Sleep,
    /// Wait on several channels at once. Pop the time limit, a `usize` count
    /// of milliseconds, when the wait has one; then pop, for each channel from
    /// the last, the `usize` that names it and the address of its optional.
    /// The next value of a channel that holds one goes to its optional, one
    /// picked at random from those that hold one, and its place among the
    /// channels is pushed as a `usize`. The count of channels is pushed when
    /// the time limit passed, or, for a wait that does not wait, when no
    /// channel holds a value; that count plus one when each channel is closed
    /// and drained. The thread waits for one of those while none holds.
    Select
    {
        /// The count of channels.
        arms: u32,
        /// Whether the wait has a time limit.
        timed: bool,
        /// Whether the wait does not wait.
        idle: bool,
    },
    /// Pop the address of a shared object and take its lock: the thread waits
    /// while another holds it, and a lock whose holder stopped at a trap stops
    /// the program. A thread that holds the lock takes it once more.
    Lock,
    /// Pop the address of a shared object and give back its lock once.
    Unlock,
    /// Pop a value and the address of an atomic number of this integer kind,
    /// and add the value to the number, or subtract it when the flag is set,
    /// in one op; the result wraps.
    AtomicAdd(DataKind, bool),
    /// Pop a new value, an expected value and the address of an atomic number
    /// of this integer kind; set the number to the new value when it holds the
    /// expected one, in one op, and push what it held before.
    AtomicCas(DataKind),
    /// Push the address of the caller's slot for the list or struct result
    /// of the running call.
    ResultAddr,
    /// Pop a length, a start, a source and the address of a slice slot;
    /// stop the program when the range passes the end of the source, else
    /// write the address of cell `start` and the length in the slot, and
    /// push its address.
    MakeSlice
    {
        /// The size of a cell.
        stride: u32,
        /// What the source is.
        from: SliceSource,
    },
    /// Pop a cell number, then the address of a slice; stop the program when
    /// the number is outside the slice, else push the address of the cell.
    SliceCell
    {
        /// The size of a cell.
        stride: u32,
        /// The number of the first cell: 0 or 1.
        first: u8,
    },
    /// Pop a cell number, then the address of the box of an object; stop the
    /// program when the box holds no object (the zero word), else push the
    /// address of its fields.
    ObjectCell
    {
        /// The size of the fields.
        stride: u32,
    },
    /// Pop the address of a text slot; write the static text of this index
    /// there, with room 0, and push the address.
    Text(u32),
    /// Pop the address of a plain list slot; write the static list of this
    /// index there, with room 0, and push the address.
    StaticSeq(u32),
    /// Push the address of the cells of the static list of this index, the
    /// source of a blit into a counted list.
    SeqAddr(u32),
    /// Pop one value for each value piece of this format, the last piece on
    /// top, then the address of a text slot; write the text of each piece
    /// in a new heap block, keep it in the slot, and push the address.
    Format(u32),
    /// Pop the address of a value of this kind; free each text and each plain
    /// list in it whose room is above 0, the cells of a list dropped
    /// first, and leave each blank.
    Drop(DataKind),
    /// Pop the address of a value of this kind; count one more holder of each
    /// counted block in it (text, plain lists, objects and closure records),
    /// so the value read and its duplicate share the blocks; a pinned block
    /// is copied at once.
    DupSeqs(DataKind),
    /// Pop the address of a value of this kind; give it a duplicate of its own
    /// of each object it reaches, at each depth, each object copied once.
    /// Text, lists and function values are shared as `DupSeqs` shares them.
    DeepSeqs(DataKind),
    /// Pop the address of a value of this kind; give each text and each plain
    /// list in it a room of 0, so it reads the cells it shares and a drop of
    /// it frees nothing.
    LendSeqs(DataKind),
    /// Pop the address of a value of this kind; give each text and each plain
    /// list in it whose room is 0 and that holds cells a new heap block with
    /// the same cells, so it owns its block; the cells of a list are
    /// duplicated.
    Own(DataKind),
    /// Pop the address of a counted list of this kind, then the address of a
    /// slot; move the cells to a new heap block and write the plain list
    /// that owns it in the slot.
    ToHeap(DataKind),
    /// Pop the address of a value of the cell kind of this plain list,
    /// then the address of the list; give the list a block of its own with
    /// room for one more cell, move the value into the new last cell and
    /// leave the default of the cell kind in its place.
    AddCell(DataKind),
    /// Pop the address of a plain list of this kind; stop the program
    /// when it holds no cells, else drop its last cell when the list owns its
    /// block, and take one from its count.
    RemoveCell(DataKind),
    /// Pop the address of an index, then the address of a ဇယား of this kind;
    /// push the number of the row that holds the index, an `isize`, or -1
    /// when no row holds it.
    RowFind(DataKind),
    /// Pop the address of a value, then the address of an index, then the
    /// address of a ဇယား of this kind; give the ဇယား blocks of its own, then
    /// move the value into the row that holds the index, dropping its old
    /// value and the index given, or move both into a new last row. Each
    /// address given is left at the default of its kind.
    SetRow(DataKind),
    /// Pop the address of an index, then the address of a ဇယား of this kind;
    /// when a row holds the index, give the ဇယား blocks of its own and remove
    /// the row, dropping its index and its value.
    RemoveRow(DataKind),
    /// Pop a character, then a character number, then the address of text;
    /// stop the program when the number is outside the text, else give the
    /// text a block of its own and put the character in place of that one.
    SetChar
    {
        /// The number of the first character: 0 or 1.
        first: u8,
    },
    /// Pop a value of this kind, a character or the address of text or a view
    /// of text, then the address of text; give the text a block of its own
    /// with room for the u8s of the value, and add them at its end.
    AddText(DataKind),
    /// Pop the address of a value of the cell kind of this plain list, then a
    /// cell number, then the address of the list; stop the program when the
    /// number is past the count, else give the list a block of its own with
    /// room for one more cell, move the cells from that number on one cell
    /// on, move the value into the cell at the number and leave the default
    /// of the cell kind in its place.
    InsertCell
    {
        /// The list kind.
        kind: DataKind,
        /// The number of the first cell: 0 or 1.
        first: u8,
    },
    /// Pop a value of this kind, a character or the address of text or a view
    /// of text, then a character number, then the address of text; stop the
    /// program when the number is past the character count, else give the
    /// text a block of its own and put the u8s of the value in front of that
    /// character.
    InsertText
    {
        /// The kind of the value.
        kind: DataKind,
        /// The number of the first character: 0 or 1.
        first: u8,
    },
    /// Pop a value of this kind, a character or the address of text or a view
    /// of text, then the last and the first number of a range, then the
    /// address of text; stop the program when a number lies outside the text,
    /// the last comes before the first, or an edge cuts a character, else give
    /// the text a block of its own and put the u8s of the value in place of
    /// the range, both ends included.
    ReplaceText
    {
        /// The kind of the value.
        kind: DataKind,
        /// Whether the numbers count characters from 1, not u8 cells from 0.
        chars: bool,
    },
    /// Pop the addresses of two plain lists, the right one first;
    /// push whether the two hold the same count of cells, each equal to the
    /// other's.
    SeqEq(DataKind),
    /// Pop the address of text; push the number of its characters, a
    /// `usize`.
    CharCount,
    /// Pop a u8 number, then the address of text; stop the program when the
    /// number is outside the text or inside a character, else push the
    /// character that starts there.
    CharAtOctet,
    /// Pop a character number, then the address of text; stop the program
    /// when the number is outside the text, else push the character.
    CharAt
    {
        /// The number of the first character: 0 or 1.
        first: u8,
    },
    /// Pop the addresses of two texts or views of text; push whether the two
    /// hold the same u8s.
    TextEq,
    /// Look at the address of a view of text on the stack, leaving it there;
    /// stop the program when the view starts or ends inside a character.
    TextEdges,
    /// Look at the address of a plain list of u8s on the stack, leaving it
    /// there; stop the program when the u8s are not UTF-8.
    CheckUtf8,
    /// Pop the address of text or a plain list; pin its block, so a duplicate
    /// copies it: an address of one of its cells is taken.
    Pin,
    /// Pop the address of an object; push the address of its block, which
    /// holds one more count of it.
    ObjToPtr,
    /// Pop a pointer to the block of an object, then the address of a slot;
    /// write the object into the slot, which takes the count the pointer
    /// held.
    PtrToObj,
}

impl Op
{
    /// The target of a jump.
    ///
    /// # Returns
    ///
    /// The op index, or `None` for an op that does not jump.
    pub fn target(self) -> Option<u32>
    {
        match self
        {
            Op::Jump(t) | Op::JumpIfFalse(t) | Op::JumpIfTrue(t) => Some(t),
            _ => None,
        }
    }

    /// The same jump with another target.
    ///
    /// # Arguments
    ///
    /// * `to` - The new target.
    ///
    /// # Returns
    ///
    /// The op; an op that does not jump comes back unchanged.
    pub fn retarget(self, to: u32) -> Op
    {
        match self
        {
            Op::Jump(_) => Op::Jump(to),
            Op::JumpIfFalse(_) => Op::JumpIfFalse(to),
            Op::JumpIfTrue(_) => Op::JumpIfTrue(to),
            other => other,
        }
    }

    /// The op name, such as `load_local`; an operator op is named with the
    /// short name of its operator, such as `add` or `lt`.
    ///
    /// # Returns
    ///
    /// The name.
    pub fn name(self) -> &'static str
    {
        match self
        {
            Op::Prefix(op) => op.mnemonic(),
            Op::Infix(op) => op.mnemonic(),
            Op::Compare(op) => op.mnemonic(),
            _ => self.into(),
        }
    }

    /// The operand as listing text, such as `l3` or `0:isize`.
    ///
    /// # Returns
    ///
    /// The text, or `None` for an op without an operand.
    pub fn operand(self) -> Option<String>
    {
        let text = match self
        {
            Op::Push(v) => v.to_string(),
            Op::LocalAddr(n) | Op::LocalRef(n) => format!("l{n}"),
            Op::GlobalAddr(n) => format!("g{n}"),
            Op::Convert(kind) => kind.name(),
            Op::Jump(t) | Op::JumpIfFalse(t) | Op::JumpIfTrue(t) => format!("@{t}"),
            Op::JumpTable(n) => n.to_string(),
            Op::Call(f)
            | Op::Spawn(f)
            | Op::FnAddr(f)
            | Op::Closure { func: f, .. } => format!("f{f}"),
            Op::Wait(kind) => kind.map(|k| k.name()).unwrap_or_default(),
            Op::PipeNew(room) => room.map(|r| r.to_string()).unwrap_or_default(),
            Op::PipeSend(kind) | Op::PipeReceive(kind) => kind.name(),
            Op::Select { arms, timed, idle } =>
            {
                let end = [(timed, " timed"), (idle, " idle")]
                    .into_iter()
                    .find(|(on, _)| *on);
                format!("{arms}{}", end.map_or("", |(_, t)| t))
            }
            Op::AtomicAdd(kind, sub) =>
            {
                format!("{}{}", if sub { "sub " } else { "" }, kind.name())
            }
            Op::AtomicCas(kind) => kind.name(),
            Op::CallValue(n) => n.to_string(),
            Op::Host(func) => <&str>::from(func).to_string(),
            Op::Foreign(f) => format!("c{f}"),
            Op::PrintText(t) | Op::Text(t) => format!("t{t}"),
            Op::StaticSeq(s) | Op::SeqAddr(s) => format!("s{s}"),
            Op::Format(f) => format!("fmt{f}"),
            Op::Trap(code) => <&str>::from(code).to_string(),
            Op::Rings(act) => act.as_ref().to_string(),
            Op::RingStat(n) => n.to_string(),
            Op::Wrap(op) => op.mnemonic().to_string(),
            Op::Load(kind)
            | Op::Store(kind)
            | Op::Take(kind)
            | Op::Blit(kind)
            | Op::Zero(kind)
            | Op::ListEq(kind)
            | Op::Drop(kind)
            | Op::DupSeqs(kind)
            | Op::DeepSeqs(kind)
            | Op::LendSeqs(kind)
            | Op::Own(kind)
            | Op::ToHeap(kind)
            | Op::AddCell(kind)
            | Op::RemoveCell(kind)
            | Op::RowFind(kind)
            | Op::SetRow(kind)
            | Op::RemoveRow(kind)
            | Op::AddText(kind)
            | Op::SeqEq(kind)
            | Op::MemFill(kind)
            | Op::PrintList(kind)
            | Op::PrintEnum(kind)
            | Op::CLeave(kind) => kind.name(),
            Op::Halt { cause, kind } =>
            {
                let cause: &'static str = cause.into();
                kind.map_or_else(
                    || cause.to_string(),
                    |k| format!("{cause} {}", k.name()),
                )
            }
            Op::MakeSlice { stride, from } =>
            {
                format!("{stride} {}", slice_source_text(from))
            }
            Op::CLoad { kind, offset } | Op::CStore { kind, offset } =>
            {
                format!("{} at {offset}", kind.name())
            }
            Op::SliceCell { stride, first: 0 } | Op::ObjectCell { stride } =>
            {
                stride.to_string()
            }
            Op::SliceCell { stride, first } => format!("{stride} from {first}"),
            Op::Index { len, first: 0 } => len.to_string(),
            Op::Index { len, first } => format!("{len} from {first}"),
            Op::CharAt { first: 1 } | Op::SetChar { first: 1 } => "from 1".to_string(),
            Op::InsertCell { kind, first: 0 } | Op::InsertText { kind, first: 0 } =>
            {
                kind.name()
            }
            Op::InsertCell { kind, first } | Op::InsertText { kind, first } =>
            {
                format!("{} from {first}", kind.name())
            }
            Op::ReplaceText { kind, chars: false } => kind.name(),
            Op::ReplaceText { kind, chars: true } => format!("{} chars", kind.name()),
            Op::PtrAdd(s)
            | Op::PtrSub(s)
            | Op::Alloc(s)
            | Op::Realloc(s)
            | Op::MemBlit(s)
            | Op::MemMove(s) => s.to_string(),
            Op::Ret
            | Op::Print
            | Op::Pop
            | Op::Free
            | Op::CRevoke
            | Op::Dup
            | Op::ResultAddr
            | Op::PipeClose
            | Op::Sleep
            | Op::Lock
            | Op::Unlock
            | Op::CharCount
            | Op::CharAt { .. }
            | Op::SetChar { .. }
            | Op::TextEq
            | Op::CharAtOctet
            | Op::TextEdges
            | Op::CheckUtf8
            | Op::Pin
            | Op::ObjToPtr
            | Op::PtrToObj =>
            {
                return None;
            }
            Op::Prefix(_) | Op::Infix(_) | Op::Compare(_) => return None,
        };
        Some(text)
    }
}

/// The text of a slice source in a listing.
///
/// # Arguments
///
/// * `from` - The source.
///
/// # Returns
///
/// The count of a list, or a word for the other sources.
fn slice_source_text(from: SliceSource) -> String
{
    match from
    {
        SliceSource::List(n) => format!("of {n}"),
        SliceSource::Checked => "checked".to_string(),
        SliceSource::Slice => "of slice".to_string(),
        SliceSource::Block => "of block".to_string(),
    }
}

impl fmt::Display for Op
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result
    {
        let name = self.name();
        match self.operand()
        {
            Some(operand) => write!(f, "{name} {operand}"),
            None => f.write_str(name),
        }
    }
}
