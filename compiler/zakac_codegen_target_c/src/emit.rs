use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Arc;

use bon::Builder;
use strum::IntoEnumIterator;
use zaka_host::Grant;
use zaka_host::Grants;
use zakac_borrow_checker::crossing_fns;
use zakac_borrow_checker::light_fns;
use zakac_borrow_checker::options::OverflowMode;
use zakac_borrow_checker::starts_threads;
use zakac_host_errors::Error;
use zakac_i18n::t;
use zakac_ir_builder::ir::Func;
use zakac_ir_builder::ir::Module;
use zakac_ir_builder::ir::Place;
use zakac_ir_builder::ir::Stmt;
use zakac_ir_builder::ir::fn_shape;
use zakac_ir_builder::ir::shown_name;
use zakac_ir_builder::spans::spell_repeats;
use zakac_rust_sugars::do_for;
use zakac_rust_sugars::do_if;
use zakac_rust_sugars::ret_if;
use zakac_rust_sugars::tern;
use zakac_semcheck::fn_kind::FnKind;
use zakac_semcheck::kind::DataKind;
use zakac_semcheck::value::FALSE_TEXT;
use zakac_semcheck::value::NULL_TEXT;
use zakac_semcheck::value::TRUE_TEXT;
use zakac_span::source_file::SourceFile;
use zakac_span::span::Span;

use crate::callbacks::CALLBACK_SOURCE;
use crate::callbacks::bridge_kinds;
use crate::callbacks::cb_source;
use crate::callbacks::fits;
use crate::callbacks::shape_name;
use crate::descriptors::DATA_TEXT;
use crate::descriptors::Descriptors;
use crate::descriptors::FAULT_BARE;
use crate::descriptors::FAULT_TEXT;
use crate::descriptors::FN_LEAD;
use crate::descriptors::FN_TAIL;
use crate::descriptors::GOOD_BARE;
use crate::descriptors::GOOD_TEXT;
use crate::descriptors::NO_DATA_TEXT;
use crate::exports::EXPORT_KINDS;
use crate::exports::exported;
use crate::exports::init_stmts;
use crate::exports::lib_source;
use crate::ffi::FFI_SOURCE;
use crate::ffi::FfiCall;
use crate::ffi::ffi_source;
use crate::ffi::wrapper_proto;
use crate::kinds::c_kind;
use crate::kinds::is_blob;
use crate::kinds::mem_name;
use crate::kinds::ops_name;
use crate::options::RunCheck;
use crate::options::TargetCOptions;

/// The header that picks the run-time checks and the call depth limit;
/// the runtime includes it, so its own files keep the checks too.
pub const CHECKS_HEADER: &str = "zaka_checks.h";
/// The header each generated file includes.
pub const KINDS_HEADER: &str = "zaka_kinds.h";
/// The texts of the place of a stop and of its backtrace: the name in the
/// runtime, then its name in the locale.
const STOP_TEXTS: [(&str, &str); 8] = [
    ("where_text", "target_c.where"),
    ("in_text", "target_c.in"),
    ("backtrace_text", "target_c.backtrace"),
    ("call_at_text", "target_c.call_at"),
    ("call_text", "target_c.call"),
    ("call_again_text", "target_c.call_again"),
    ("calls_more_text", "target_c.calls_more"),
    ("full_hint_text", "target_c.full_hint"),
];

/// The words a print writes, each with its field in the table of a program.
const WORDS: [(&str, &str); 11] = [
    ("true_text", TRUE_TEXT),
    ("false_text", FALSE_TEXT),
    ("null_text", NULL_TEXT),
    ("good_text", GOOD_TEXT),
    ("fault_text", FAULT_TEXT),
    ("good_bare", GOOD_BARE),
    ("fault_bare", FAULT_BARE),
    ("data_text", DATA_TEXT),
    ("no_data_text", NO_DATA_TEXT),
    ("fn_lead", FN_LEAD),
    ("fn_tail", FN_TAIL),
];

/// The texts of the table of a program, from the locale of the compiler:
/// each target writes them in its own form.
pub struct TableTexts
{
    /// The template of each trap, in the order of `enum zk_trap`.
    pub trap: Vec<String>,
    /// What each right covers, then the whole environment.
    pub permission: Vec<String>,
    /// The flag that grants each right.
    pub flags: Vec<String>,
    /// Each field of the table that holds one text, with its text.
    pub single: Vec<(&'static str, String)>,
}

/// The C names of the members of `enum zk_right`, in their order: the order
/// of the grants, the permission texts and the flags of the table, which the
/// native target writes one after another.
pub const RIGHTS: [&str; 5] =
    ["ZK_RIGHT_READ", "ZK_RIGHT_WRITE", "ZK_RIGHT_ENV", "ZK_RIGHT_FFI", "ZK_RIGHT_RUN"];

/// The texts of the table of a program.
///
/// # Returns
///
/// The texts.
pub fn table_texts() -> TableTexts
{
    let trap = trap_texts().into_iter().map(|(_, t)| t).collect();
    let words = ["read", "write", "env", "ffi", "run", "env_all"];
    let permission = words.map(|k| {
        let mark = format!("target_c.permission.{k}");
        t!(&mark).to_string()
    });
    let flags = ["read", "write", "env", "ffi", "run"].map(|k| format!("--allow-{k}"));
    let mut single = vec![
        ("ask_text", t!("target_c.permission.ask").to_string()),
        ("stopped_text", t!("target_c.stopped").to_string()),
    ];
    single.extend(STOP_TEXTS.map(|(name, mark)| {
        let mark = mark.to_string();
        (name, t!(&mark).to_string())
    }));
    single.extend(WORDS.map(|(name, text)| (name, text.to_string())));
    #[rustfmt::skip]
    return TableTexts { trap, permission: permission.to_vec(), flags: flags.to_vec(), single };
}

/// The site of the start of a source region: its file, line and column, each
/// counted as a stop names them.
///
/// # Arguments
///
/// * `files` - The source files, in source map order.
/// * `span` - The region.
///
/// # Returns
///
/// The site, or `None` for a placeholder or a region outside each file.
pub fn site_mark(files: &[Arc<SourceFile>], span: Span) -> Option<(u32, u32, u32)>
{
    ret_if!(span.is_placeholder(), None);
    let lo = span.lo;
    let inside = |f: &&Arc<SourceFile>| f.start_pos <= lo && lo <= f.end_pos();
    let (n, file) = files.iter().enumerate().find(|(_, f)| inside(f))?;
    let (line, col) = file.lookup_file_pos(&file.relative_position(&lo));
    Some((n as u32, line as u32, col.as_u32() + 1))
}

/// The C name of the table of the program, which `main` hands to `zk_start`.
pub const PROGRAM_TABLE: &str = "zk_the_program";

/// The file of generated descriptors and texts.
pub const KINDS_SOURCE: &str = "zaka_kinds.c";
/// The file that holds `main`.
pub const MAIN_SOURCE: &str = "main.c";

/// One generated C file.
#[derive(Debug, Clone, PartialEq, Eq, Builder)]
pub struct CFile
{
    /// The file name, with no folder.
    #[builder(into)]
    pub name: String,
    /// The C text.
    pub text: String,
}

/// Translate a checked program to C: a file for each module, the shared
/// header, the file of generated descriptors and texts, and `main.c`.
///
/// # Arguments
///
/// * `module` - The IR, after the ownership check.
/// * `files` - The source files of the program, in source map order: the module
///   of a function or a global is the file its span starts in.
/// * `options` - The choices of the C target.
///
/// # Returns
///
/// The files, or the construct the C target cannot build at present.
pub fn emit(
    module: &Module, files: &[Arc<SourceFile>], options: TargetCOptions,
    grants: &Grants,
) -> Result<Vec<CFile>, Error>
{
    // The backends write each cell, so a repeated cell is spelled out first.
    let spelled = spell_repeats(module);
    let module = &spelled;
    #[rustfmt::skip]
    let mut shared = Shared::builder().module(module).options(options).files(files.to_vec())
        .grants(grants.clone()).safe_points(starts_threads(module)).light(light_fns(module))
        .build();
    let mut units = vec![String::new(); files.len().max(1)];
    let unit_of = |lo| files.iter().rposition(|f| f.start_pos <= lo).unwrap_or(0);
    // With `--threads isolated` the globals are fields of the block of each
    // thread, which `zk_lib_gs` gives.
    let globals = module.globals.iter().enumerate().filter(|_| !options.isolated);
    for (n, g) in globals
    {
        shared.span = g.span;
        let decl = shared.decl(&global_name(n as u32), g.kind, &g.name);
        let _ = writeln!(units[unit_of(g.span.lo)], "{decl};");
    }
    for (n, f) in module.funcs.iter().enumerate()
    {
        let text = FnGen::new(&mut shared, Some(f)).func(n as u32);
        units[unit_of(f.span.lo)].push_str(&text);
    }
    let start = FnGen::new(&mut shared, None);
    let main = tern!(options.lib, start.lib_init(), start.main());
    let mut exports = exported(module);
    // Each thread holds globals of its own, so no call needs the lock.
    do_if!(options.isolated, exports.iter_mut().for_each(|e| e.free = true));
    let shapes: Vec<Option<usize>> =
        exports.iter().map(|e| shared.cb_shape(e.kind)).collect();
    do_if!(shapes.contains(&None), _ = shared.missing(EXPORT_KINDS));
    let shapes: Vec<usize> = shapes.into_iter().flatten().collect();
    // A closure can go to a C function that takes a function value.
    let fn_params = module.foreign.iter().flat_map(|f| f.params.iter().copied());
    let fn_params: Vec<DataKind> = fn_params.filter(|k| k.is_fn()).collect();
    // So can a function: C calls each one through a bridge and the runtime,
    // which hold the rules of OS threads.
    let platform = options.platform_bits;
    do_for!(k in fn_params, _ = shared.cb_shape(k));
    let threads = crate::threads::threads_source(&mut shared);
    let header = shared.header();
    let kinds = shared.kinds_source();
    let ffi =
        ffi_source(&module.foreign, &shared.ffi_calls, &shared.cb_kinds, platform);
    let missing = shared.missing.map(|what| Error::NotForTargetC { what });
    ret_if!(let Some(reason) = missing, Err(reason));
    let mut out: Vec<CFile> = units
        .into_iter()
        .enumerate()
        .map(|(n, text)| {
            let name = files.get(n).map(|f| f.name.to_string()).unwrap_or_default();
            unit_file(n, &name, &text)
        })
        .collect();
    out.push(CFile::builder().name(CHECKS_HEADER).text(checks_header(options)).build());
    out.push(CFile::builder().name(KINDS_HEADER).text(header).build());
    out.push(CFile::builder().name(KINDS_SOURCE).text(kinds).build());
    out.push(CFile::builder().name(MAIN_SOURCE).text(main).build());
    do_if!(let Some(text) = threads, out.push(CFile::builder().name(crate::threads::THREADS_SOURCE).text(text).build()));
    do_if!(
        !module.foreign.is_empty(),
        out.push(CFile::builder().name(FFI_SOURCE).text(ffi).build())
    );
    let cb = cb_source(&shared.cb_kinds, platform, &mut shared.descr);
    let cb = cb
        + &tern!(options.lib, lib_source(&exports, &shapes, platform), String::new());
    do_if!(
        !shared.cb_kinds.is_empty(),
        out.push(CFile::builder().name(CALLBACK_SOURCE).text(cb).build())
    );
    Ok(out)
}

/// The text of the header that picks the run-time checks and the call
/// depth limit.
///
/// # Arguments
///
/// * `options` - The choices of the C target.
///
/// # Returns
///
/// The C text.
fn checks_header(options: TargetCOptions) -> String
{
    let checks: String = RunCheck::iter()
        .map(|f| {
            format!("#define {} {}\n", f.macro_name(), u8::from(options.checks.has(f)))
        })
        .collect();
    format!(
        "/* The run-time checks of the program. */\n#ifndef ZAKA_CHECKS_H\n#define \
         ZAKA_CHECKS_H\n\n{checks}#define ZK_MAX_DEPTH {}\n#define ZK_DEBUG_INFO \
         {}\n\n#endif\n",
        options.max_depth,
        u8::from(options.debug_info),
    )
}

/// The file of one module.
///
/// # Arguments
///
/// * `n` - The number of the module.
/// * `name` - The name of its source file.
/// * `text` - Its globals and functions.
///
/// # Returns
///
/// The file, `m<n>.c`.
fn unit_file(n: usize, name: &str, text: &str) -> CFile
{
    let text =
        format!("/* {} */\n#include \"{KINDS_HEADER}\"\n\n{text}", comment(name));
    CFile::builder().name(format!("m{n}.c")).text(text).build()
}

/// The C name of a global.
///
/// # Arguments
///
/// * `n` - The index of the global.
///
/// # Returns
///
/// The name.
pub fn global_name(n: u32) -> String { format!("zk_g{n}") }

/// The first line of a function that reaches a global of `--threads
/// isolated`: the block of the calling thread.
const GS_LINE: &str = "    zk_globals *zk_gs = zk_lib_gs();\n";

/// The C name of a function.
///
/// # Arguments
///
/// * `n` - The index of the function.
///
/// # Returns
///
/// The name.
pub fn func_name(n: u32) -> String { format!("zk_f{n}") }

/// The C name of the record of a function, the value its address gives.
///
/// # Arguments
///
/// * `n` - The index of the function.
///
/// # Returns
///
/// The name, `zk_r<n>`.
pub fn record_name(n: u32) -> String { format!("zk_r{n}") }

/// Text that can stand inside a C comment.
///
/// # Arguments
///
/// * `text` - The text.
///
/// # Returns
///
/// The text, with each `*/` broken up.
pub fn comment(text: &str) -> String { text.replace("*/", "* /") }

/// A C string literal of text: quotes, backslashes and control characters
/// escaped, each other character as its UTF-8 octets.
///
/// # Arguments
///
/// * `text` - The text.
///
/// # Returns
///
/// The literal, quotes included.
pub fn c_string(text: &str) -> String
{
    let mut out = String::from("\"");
    for c in text.chars()
    {
        match c
        {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            // C11 reads ??) and kin as trigraphs; \? is a ? in each spot.
            '?' => out.push_str("\\?"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            // An octal escape reads three digits at most, so the text after
            // it never joins it.
            c if (c as u32) < 0x20 || c == '\u{7f}' =>
            {
                let _ = write!(out, "\\{:03o}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// State shared across the functions of a program.
#[derive(Builder)]
pub(crate) struct Shared<'m>
{
    /// The program.
    pub(crate) module: &'m Module,
    /// The choices of the C target.
    pub(crate) options: TargetCOptions,
    /// Whether the program starts threads, so each round of a loop passes a
    /// safe point of the ring collector.
    #[builder(default)]
    pub(crate) safe_points: bool,
    /// The functions whose threads can run as light tasks.
    #[builder(default)]
    pub(crate) light: std::collections::BTreeSet<u32>,
    /// The rights the build grants the program.
    pub(crate) grants: Grants,
    /// The first construct the C target cannot build at present.
    pub(crate) missing: Option<String>,

    /// The kind descriptors the program needs.
    #[builder(default)]
    pub(crate) descr: Descriptors,
    /// The place in the source of the statement or slot being written.
    #[builder(default)]
    pub(crate) span: Span,

    /// Each C call shape met so far; its index names its wrapper.
    #[builder(default)]
    pub(crate) ffi_calls: Vec<FfiCall>,
    /// Whether the program makes a closure.
    #[builder(default)]
    pub(crate) made_closure: bool,
    /// The functions a thread runs, each with a step of its own.
    #[builder(default)]
    pub(crate) spawned: std::collections::BTreeSet<u32>,
    /// The functions a parallel map runs, each with a step of its own.
    #[builder(default)]
    pub(crate) mapped: std::collections::BTreeSet<u32>,
    /// The functions of the rounds of a parallel loop, each with a step of its
    /// own.
    #[builder(default)]
    pub(crate) rounds: std::collections::BTreeSet<u32>,
    /// Each function kind C can get as a closure; its index names its shape.
    #[builder(default)]
    pub(crate) cb_kinds: Vec<DataKind>,
    /// The source files, for the line and column of a site.
    files: Vec<Arc<SourceFile>>,
    /// Each site a stop can name, as its file, line and column; index 0 names
    /// none, so the table starts with a blank.
    #[builder(default = vec![(0, 0, 0)])]
    sites: Vec<(u32, u32, u32)>,
    /// The index of each site in `sites`.
    #[builder(default)]
    site_index: HashMap<(u32, u32, u32), u32>,
}

impl Shared<'_>
{
    /// The index of the site of a source region in the site table, noted on
    /// its first use: the file, the line and the column of its start.
    ///
    /// # Arguments
    ///
    /// * `span` - The region.
    ///
    /// # Returns
    ///
    /// The index, or `None` for a placeholder or a region outside each file.
    pub(crate) fn site_of(&mut self, span: Span) -> Option<u32>
    {
        let mark = site_mark(&self.files, span)?;
        ret_if!(let Some(i) = self.site_index.get(&mark), Some(*i));
        let i = self.sites.len() as u32;
        self.sites.push(mark);
        self.site_index.insert(mark, i);
        Some(i)
    }

    /// The bit count of the platform-sized kinds.
    ///
    /// # Returns
    ///
    /// The bit count.
    pub(crate) fn platform(&self) -> u16 { self.options.platform_bits }

    /// The index of the shape of a function kind C can get as a closure,
    /// noted on its first use.
    ///
    /// # Arguments
    ///
    /// * `kind` - The function kind.
    ///
    /// # Returns
    ///
    /// The index, or `None` for a kind whose closure cannot go to C.
    pub(crate) fn cb_shape(&mut self, kind: DataKind) -> Option<usize>
    {
        let platform = self.platform();
        let f = kind.as_fn().filter(|f| fits(f, platform))?;
        let at = self.cb_kinds.iter().position(|k| *k == kind);
        do_if!(at.is_none(), self.cb_kinds.push(kind));
        // The descriptors the bridge names are made now, before the file of
        // descriptors is written.
        bridge_kinds(f, platform).into_iter().for_each(|k| _ = self.descr.of(k));
        Some(at.unwrap_or(self.cb_kinds.len() - 1))
    }

    /// Note a construct the C target cannot build at present; the first one
    /// is reported.
    ///
    /// # Arguments
    ///
    /// * `what` - The construct.
    ///
    /// # Returns
    ///
    /// C text that stands in for it.
    pub(crate) fn missing(&mut self, what: impl Into<String>) -> String
    {
        do_if!(self.missing.is_none(), self.missing = Some(what.into()));
        "0".into()
    }

    /// The C kind of a value of a data kind: the C scalar, or
    /// `unsigned char *` for a block, which a value names through its address.
    ///
    /// # Arguments
    ///
    /// * `kind` - The data kind.
    ///
    /// # Returns
    ///
    /// The C kind name.
    pub(crate) fn kind(&mut self, kind: DataKind) -> String
    {
        let platform = self.platform();
        ret_if!(is_blob(kind), "unsigned char *".into());
        c_kind(kind, platform).unwrap_or_else(|| {
            self.missing(format!("the kind {}", kind.name()));
            "int".into()
        })
    }

    /// The size of a kind in octets.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind.
    ///
    /// # Returns
    ///
    /// The size.
    pub(crate) fn size(&self, kind: DataKind) -> u32 { kind.size(self.platform()) }

    /// The name of an integer kind in the names of its runtime functions,
    /// noting a kind that is no integer.
    ///
    /// # Arguments
    ///
    /// * `kind` - The integer kind.
    ///
    /// # Returns
    ///
    /// The name, such as `i32`.
    pub(crate) fn ops(&mut self, kind: DataKind) -> String
    {
        let platform = self.platform();
        ops_name(kind, platform).unwrap_or_else(|| {
            self.missing(format!("integer operations on {}", kind.name()))
        })
    }

    /// The name of a scalar kind in `zk_ld_<N>` and `zk_st_<N>`.
    ///
    /// # Arguments
    ///
    /// * `kind` - The scalar kind.
    ///
    /// # Returns
    ///
    /// The name, such as `i32` or `p`.
    pub(crate) fn mem(&mut self, kind: DataKind) -> String
    {
        self.kind(kind);
        let platform = self.platform();
        mem_name(kind, platform).unwrap_or_else(|| {
            self.missing(format!("a load or store of {}", kind.name()))
        })
    }

    /// The declaration of storage for a value of a kind, zeroed, with its
    /// Zaka name in a comment: a C scalar, or an aligned block of octets.
    ///
    /// # Arguments
    ///
    /// * `c_name` - The C name.
    /// * `kind` - The data kind.
    /// * `name` - The Zaka name.
    ///
    /// # Returns
    ///
    /// The declaration, with no semicolon.
    pub(crate) fn decl(&mut self, c_name: &str, kind: DataKind, name: &str) -> String
    {
        format!("{} = {{0}}", self.bare_decl(c_name, kind, name))
    }

    /// The declaration of storage, with no initializer.
    ///
    /// # Arguments
    ///
    /// * `c_name` - The C name.
    /// * `kind` - The data kind.
    /// * `name` - The Zaka name.
    ///
    /// # Returns
    ///
    /// The declaration, with no semicolon.
    fn bare_decl(&mut self, c_name: &str, kind: DataKind, name: &str) -> String
    {
        let note = comment(name);
        ret_if!(!is_blob(kind), format!("{} {c_name} /* {note} */", self.kind(kind)));
        let (size, align) = (self.size(kind).max(1), kind.align(self.platform()));
        format!("_Alignas({align}) unsigned char {c_name}[{size}] /* {note} */")
    }

    /// The signature of a function. A list or struct parameter comes in through
    /// its address; one the function can change is copied into a local of
    /// its own, as the VM copies it into the callee's frame. A list or
    /// struct result goes out through the address `zk_ret` the caller gives.
    ///
    /// # Arguments
    ///
    /// * `n` - The index of the function.
    ///
    /// # Returns
    ///
    /// The signature, with no semicolon.
    pub(crate) fn signature(&mut self, n: u32) -> String
    {
        let f = &self.module.funcs[n as usize];
        let blob_ret = f.ret.is_some_and(is_blob);
        let ret =
            f.ret.filter(|_| !blob_ret).map_or_else(|| "void".into(), |k| self.kind(k));
        let mut params = Vec::new();
        do_if!(blob_ret, params.push("unsigned char *zk_ret".to_string()));
        for (i, s) in f.locals[..f.params as usize].iter().enumerate()
        {
            let name = tern!(copied_param(f, i), format!("zk_a{i}"), format!("l{i}"));
            params.push(format!("{} {name}", self.kind(s.kind)));
        }
        let params = tern!(params.is_empty(), "void".into(), params.join(", "));
        format!("{ret} {}({params})", func_name(n))
    }

    /// The C kind of a pointer to a function of a function kind, for a call
    /// through a function value: the function itself, or the thunk of a
    /// closure, which takes the address of the record last.
    ///
    /// # Arguments
    ///
    /// * `f` - The function kind.
    /// * `bound` - Whether it is the thunk of a closure.
    ///
    /// # Returns
    ///
    /// The C kind, such as `int64_t (*)(int64_t, unsigned char *)`.
    pub(crate) fn fn_pointer(&mut self, f: &FnKind, bound: bool) -> String
    {
        let (params, ret) = fn_shape(f);
        let blob_ret = ret.is_some_and(is_blob);
        let r =
            ret.filter(|_| !blob_ret).map_or_else(|| "void".into(), |k| self.kind(k));
        let mut list: Vec<String> = Vec::new();
        do_if!(blob_ret, list.push("unsigned char *".into()));
        list.extend(params.iter().map(|k| self.kind(*k)));
        do_if!(bound, list.push("unsigned char *".into()));
        let list = tern!(list.is_empty(), "void".into(), list.join(", "));
        format!("{r} (*)({list})")
    }

    /// The shared header: the runtime, and the
    /// declaration of each global, function and descriptor.
    ///
    /// # Returns
    ///
    /// The C text.
    fn header(&mut self) -> String
    {
        let bits = self.platform();
        let mut out = format!(
            "/* The kinds, globals and functions of the program. */\n#ifndef \
             ZAKA_KINDS_H\n#define ZAKA_KINDS_H\n\n#include \
             \"zaka_target_c_runtime.h\"\n\n_Static_assert(sizeof(void *) * 8 == \
             {bits}, \"--platform-bits must equal the width of an address\");\n\n"
        );
        let module = self.module;
        ret_if!(self.options.isolated, self.isolated_header(out));
        for (n, g) in module.globals.iter().enumerate()
        {
            let decl = self.bare_decl(&global_name(n as u32), g.kind, &g.name);
            let _ = writeln!(out, "extern {decl};");
        }
        self.header_rest(out)
    }

    /// The shared header of a lib of `--threads isolated`: the globals as the
    /// fields of the block of a thread, and `zk_lib_gs`, which gives the block
    /// of the calling thread, then the rest of the header.
    ///
    /// # Arguments
    ///
    /// * `out` - The header so far.
    ///
    /// # Returns
    ///
    /// The C text.
    fn isolated_header(&mut self, mut out: String) -> String
    {
        out.push_str("typedef struct zk_globals\n{\n");
        // C has no struct with no field.
        do_if!(self.module.globals.is_empty(), out.push_str("    char zk_none;\n"));
        for (n, g) in self.module.globals.iter().enumerate()
        {
            let decl = self.bare_decl(&format!("g{n}"), g.kind, &g.name);
            let _ = writeln!(out, "    {decl};");
        }
        out.push_str("} zk_globals;\nzk_globals *zk_lib_gs(void);\n");
        self.header_rest(out)
    }

    /// The rest of the shared header, after the globals: each function and
    /// descriptor.
    ///
    /// # Arguments
    ///
    /// * `out` - The header so far.
    ///
    /// # Returns
    ///
    /// The C text.
    fn header_rest(&mut self, mut out: String) -> String
    {
        let (module, bits) = (self.module, self.platform());
        for (n, f) in module.funcs.iter().enumerate()
        {
            let proto = self.signature(n as u32);
            let _ = writeln!(out, "{proto}; /* {} */", comment(&f.name));
            let _ = writeln!(out, "extern const zk_fnrec {};", record_name(n as u32));
        }
        for (n, call) in self.ffi_calls.iter().enumerate()
        {
            let f = &module.foreign[call.func as usize];
            let proto = wrapper_proto(f, call, n as u32, bits);
            let _ = writeln!(
                out,
                "{proto}; /* {}: {} */",
                comment(&f.lib),
                comment(&f.name)
            );
        }
        out.push_str(&crate::threads::declarations(self));
        out.push_str(&self.descr.declarations());
        let _ = writeln!(out, "extern const zk_program {PROGRAM_TABLE};");
        let shapes = (0..self.cb_kinds.len()).map(shape_name);
        shapes.for_each(|s| _ = writeln!(out, "extern const zk_cb_native_shape {s};"));
        out.push_str("\n#endif\n");
        out
    }

    /// The site table and the name of each file it names, for the place of a
    /// stop in a build with debug info.
    ///
    /// # Returns
    ///
    /// The C text.
    fn site_tables(&self) -> String
    {
        let mut out = String::from("static const char *const zk_t_site_files[] = {\n");
        do_for!(f in &self.files, {
            let name = f.name.virtual_path_string();
            let _ = writeln!(out, "    {},", c_string(&name));
        });
        out.push_str("};\nstatic const zk_site zk_t_sites[] = {\n");
        do_for!((file, line, col) in &self.sites, {
            let _ = writeln!(out, "    {{.file = {file}, .line = {line}, .col = {col}}},");
        });
        out.push_str("};\n");
        out
    }

    /// The file of generated data: the trap templates from the locale, the
    /// words a print writes, the name of each function and each descriptor.
    ///
    /// # Returns
    ///
    /// The C text.
    fn kinds_source(&self) -> String
    {
        let mut out = format!("#include \"{KINDS_HEADER}\"\n\n");
        let mut fields = self.config_fields();
        let texts = table_texts();
        // Each text names its trap, so the order of the enum never matters.
        let traps = trap_texts()
            .into_iter()
            .map(|(name, t)| format!("[{name}] = {}", c_string(&t)));
        let _ = writeln!(
            out,
            "static const char *const zk_t_trap[ZK_TRAP_COUNT] = {{{}}};",
            traps.collect::<Vec<_>>().join(", ")
        );
        fields.push(("trap_text", "zk_t_trap".into()));
        do_for!((name, text) in &texts.single, fields.push((name, c_string(text))));
        do_if!(self.options.debug_info, {
            out.push_str(&self.site_tables());
            fields.push(("sites", "zk_t_sites".into()));
            fields.push(("site_files", "zk_t_site_files".into()));
        });
        for n in 0..self.module.funcs.len() as u32
        {
            let (record, func) = (record_name(n), func_name(n));
            let _ = writeln!(
                out,
                "const zk_fnrec {record} = {{.code = (zk_code){func}, .none = NULL}};"
            );
        }
        let crossing = crossing_fns(self.module);
        out.push_str("static const zk_fn_name zk_t_fn_names[] = {\n");
        for ((n, f), crosses) in self.module.funcs.iter().enumerate().zip(crossing)
        {
            let name = c_string(shown_name(&f.name));
            let code = func_name(n as u32);
            let crosses = u8::from(crosses);
            let _ = writeln!(
                out,
                "    {{.code = (zk_code){code}, .name = {name}, .crosses = \
                 {crosses}}},"
            );
        }
        out.push_str("    {.code = NULL, .name = NULL, .crosses = 0}\n};\n");
        fields.push(("fn_names", "zk_t_fn_names".into()));
        fields.push(("fn_count", self.module.funcs.len().to_string()));
        out.push_str(&grants_source(&self.grants, &mut fields));
        out.push_str(&self.descr.definitions(self.platform()));
        let inits: Vec<String> = fields
            .iter()
            .map(|(name, value)| format!("    .{name} = {value},"))
            .collect();
        let _ = writeln!(
            out,
            "\nconst zk_program {PROGRAM_TABLE} = {{\n{}\n}};",
            inits.join("\n")
        );
        out
    }

    /// The settings of the build that the runtime reads from the table of
    /// the program.
    ///
    /// # Returns
    ///
    /// The fields of the table, each with its C value.
    fn config_fields(&self) -> Vec<(&'static str, String)>
    {
        let options = self.options;
        vec![
            ("max_depth", format!("{}u", options.max_depth)),
            ("debug_info", u8::from(options.debug_info).to_string()),
            ("max_heap", format!("{}u", options.max_heap)),
            ("checks", format!("{}u", options.checks.bits())),
        ]
    }
}

/// Whether a parameter is copied into a local of its own: a list or struct
/// parameter the function can change.
///
/// # Arguments
///
/// * `f` - The function.
/// * `i` - The index of the parameter.
///
/// # Returns
///
/// `true` when it is copied.
fn copied_param(f: &Func, i: usize) -> bool
{
    is_blob(f.locals[i].kind) && !f.shared_params.contains(&(i as u32))
}

/// The trap templates from the locale, each with the name of its member
/// of `enum zk_trap`.
///
/// # Returns
///
/// The member names and the templates.
pub fn trap_texts() -> Vec<(&'static str, String)>
{
    let pairs = [
        ("ZK_TRAP_ZERO_DIVISOR", t!("target_c.trap.zero_divisor")),
        ("ZK_TRAP_SHIFT_TOO_FAR", t!("target_c.trap.shift_too_far")),
        ("ZK_TRAP_STEP_NOT_POSITIVE", t!("target_c.trap.step_not_positive")),
        ("ZK_TRAP_OVERFLOW", t!("target_c.trap.overflow")),
        ("ZK_TRAP_INDEX_OUT_OF_RANGE", t!("target_c.trap.index_out_of_range")),
        ("ZK_TRAP_CHAR_OUT_OF_RANGE", t!("target_c.trap.char_out_of_range")),
        ("ZK_TRAP_END_BEFORE_START", t!("target_c.trap.end_before_start")),
        ("ZK_TRAP_NULL_CALL", t!("target_c.trap.null_call")),
        ("ZK_TRAP_NULL_OBJECT", t!("target_c.trap.null_object")),
        ("ZK_TRAP_CLOSED_HANDLE", t!("target_c.trap.closed_handle")),
        ("ZK_TRAP_NULL_FROM_C", t!("target_c.trap.null_from_c")),
        ("ZK_TRAP_CLOSURE_ESCAPE", t!("target_c.trap.closure_escape")),
        ("ZK_TRAP_NO_CELL_TO_REMOVE", t!("target_c.trap.no_cell_to_remove")),
        ("ZK_TRAP_NO_CHAR_TO_REMOVE", t!("target_c.trap.no_char_to_remove")),
        ("ZK_TRAP_NO_PLACE_TO_INSERT", t!("target_c.trap.no_place_to_insert")),
        ("ZK_TRAP_SLICE_OUT_OF_RANGE", t!("target_c.trap.slice_out_of_range")),
        ("ZK_TRAP_TEXT_CUT", t!("target_c.trap.text_cut")),
        ("ZK_TRAP_BAD_UTF8", t!("target_c.trap.bad_utf8")),
        ("ZK_TRAP_NOT_GOOD", t!("target_c.trap.not_good")),
        ("ZK_TRAP_NOT_GOOD_BARE", t!("target_c.trap.not_good_bare")),
        ("ZK_TRAP_NOT_FAULT", t!("target_c.trap.not_fault")),
        ("ZK_TRAP_NO_DATA", t!("target_c.trap.no_data")),
        ("ZK_TRAP_NO_ROW", t!("target_c.trap.no_row")),
        ("ZK_TRAP_NULL_DEREF", t!("target_c.trap.null_deref")),
        ("ZK_TRAP_OUT_OF_MEM", t!("target_c.trap.out_of_mem")),
        ("ZK_TRAP_OVERLAP", t!("target_c.trap.overlap")),
        ("ZK_TRAP_TOO_DEEP", t!("target_c.trap.too_deep")),
        ("ZK_TRAP_PERMISSION", t!("target_c.trap.permission_denied")),
        ("ZK_TRAP_THREAD_TRAPPED", t!("target_c.trap.thread_trapped")),
        ("ZK_TRAP_DEADLOCK", t!("target_c.trap.deadlock")),
        ("ZK_TRAP_PIPE_CLOSED", t!("target_c.trap.pipe_closed")),
        ("ZK_TRAP_THREAD_STOPPED", t!("target_c.trap.thread_stopped")),
        ("ZK_TRAP_LOCK_BROKEN", t!("target_c.trap.lock_broken")),
        ("ZK_TRAP_THREADS_NOT_POSITIVE", t!("target_c.trap.threads_not_positive")),
        ("ZK_TRAP_THREAD_WAITED", t!("target_c.trap.thread_waited")),
        ("ZK_TRAP_WRONG_VARIANT", t!("target_c.trap.wrong_variant")),
        ("ZK_TRAP_STACK_FULL", t!("target_c.trap.stack_full")),
        ("ZK_TRAP_ASSERT", t!("target_c.trap.assert")),
        ("ZK_TRAP_ASSERT_BARE", t!("target_c.trap.assert_bare")),
    ];
    pairs.into_iter().map(|(n, t)| (n, t.to_string())).collect()
}

/// The generator of one function, or of `main`.
pub(crate) struct FnGen<'s, 'm>
{
    /// State shared across functions.
    pub(crate) shared: &'s mut Shared<'m>,
    /// The function, or `None` for the top-level statements.
    pub(crate) func: Option<&'m Func>,
    /// The C text so far.
    pub(crate) out: String,
    /// The nesting depth, for indentation.
    pub(crate) depth: usize,
    /// The label number of each loop around the statement being written,
    /// innermost last; `continue` jumps to the label.
    pub(crate) loops: Vec<u32>,
    /// The number of the next label or local of its own.
    next: u32,
    /// The site the last statement marked, while no branch or loop came
    /// between, so a run of statements of one site marks it once.
    pub(crate) last_site: Option<u32>,
    /// The source region of the innermost expression being written, whose
    /// site a check in it names; `None` outside an expression.
    pub(crate) expr_span: Option<Span>,
}

impl<'s, 'm> FnGen<'s, 'm>
{
    /// A generator.
    ///
    /// # Arguments
    ///
    /// * `shared` - State shared across functions.
    /// * `func` - The function, or `None` for the top-level statements.
    ///
    /// # Returns
    ///
    /// The generator.
    fn new(shared: &'s mut Shared<'m>, func: Option<&'m Func>) -> Self
    {
        #[rustfmt::skip]
        return FnGen { shared, func, out: String::new(), depth: 1, loops: Vec::new(), next: 0,
            last_site: None, expr_span: None };
    }

    /// The bit count of the platform-sized kinds.
    ///
    /// # Returns
    ///
    /// The bit count.
    pub(crate) fn platform(&self) -> u16 { self.shared.platform() }

    /// Whether an overflow stops the program.
    ///
    /// # Returns
    ///
    /// `true` under `--overflow stop`.
    pub(crate) fn stop(&self) -> bool
    {
        self.shared.options.overflow == OverflowMode::Stop
    }

    /// A fresh number for a label or a local of its own.
    ///
    /// # Returns
    ///
    /// The number.
    pub(crate) fn fresh(&mut self) -> u32
    {
        self.next += 1;
        self.next
    }

    /// Write one line at the current depth.
    ///
    /// # Arguments
    ///
    /// * `line` - The line.
    pub(crate) fn line(&mut self, line: &str)
    {
        let _ = writeln!(self.out, "{:w$}{line}", "", w = self.depth * 4);
    }

    /// A local of its own for a value of a kind, zeroed: a C scalar or an
    /// aligned block of octets.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind.
    ///
    /// # Returns
    ///
    /// Its C name, which names the address of a block.
    pub(crate) fn temp(&mut self, kind: DataKind) -> String
    {
        let name = format!("zk_t{}", self.fresh());
        let decl = self.shared.decl(&name, kind, "");
        self.line(&format!("{decl};"));
        name
    }

    /// The C text of a slot.
    ///
    /// # Arguments
    ///
    /// * `p` - The slot.
    ///
    /// # Returns
    ///
    /// The C name; for a block, its address.
    pub(crate) fn place(&self, p: Place) -> String
    {
        match p
        {
            Place::Global(n) if self.shared.options.isolated =>
            {
                format!("(zk_gs->g{n})")
            }
            Place::Global(n) => global_name(n),
            Place::Local(n) => format!("l{n}"),
        }
    }

    /// The kind of a slot.
    ///
    /// # Arguments
    ///
    /// * `p` - The slot.
    ///
    /// # Returns
    ///
    /// The kind.
    pub(crate) fn place_kind(&self, p: Place) -> DataKind
    {
        match p
        {
            Place::Global(n) => self.shared.module.globals[n as usize].kind,
            Place::Local(n) =>
            {
                self.func.map_or(DataKind::Bool, |f| f.locals[n as usize].kind)
            }
        }
    }

    /// The address of a slot, as `unsigned char *`.
    ///
    /// # Arguments
    ///
    /// * `p` - The slot.
    ///
    /// # Returns
    ///
    /// The C text.
    pub(crate) fn addr_of(&self, p: Place) -> String
    {
        let name = self.place(p);
        tern!(is_blob(self.place_kind(p)), name, format!("((unsigned char *)&{name})"))
    }

    /// Generate the function.
    ///
    /// # Arguments
    ///
    /// * `n` - The index of the function.
    ///
    /// # Returns
    ///
    /// The C text of the function.
    fn func(mut self, n: u32) -> String
    {
        let f = self.func.expect("a function");
        let proto = self.shared.signature(n);
        // The entry of the function reads as the line of its head.
        self.line_of(f.span);
        for (i, s) in f.locals.iter().enumerate()
        {
            let param = i < f.params as usize;
            let copied = param && copied_param(f, i);
            do_if!(param && !copied, continue);
            self.shared.span = s.span;
            let decl = self.shared.decl(&format!("l{i}"), s.kind, &s.name);
            self.line(&format!("{decl};"));
            let size = self.shared.size(s.kind);
            do_if!(copied, self.line(&format!("zk_put_block(l{i}, zk_a{i}, {size});")));
        }
        self.line(&format!("ZK_ENTER({});", n + 1));
        self.block(&f.block);
        let returns = matches!(f.block.last(), Some(Stmt::Return { .. }));
        let result = f.result.filter(|_| !returns && f.ret.is_some());
        do_if!(let Some(r) = result, self.give_back(&format!("l{r}"), f.ret));
        do_if!(!returns && result.is_none(), self.line("ZK_LEAVE();"));
        // A function that reaches a global of `--threads isolated` finds the
        // block of its thread once.
        let gs = tern!(self.out.contains("zk_gs->"), GS_LINE, "");
        format!("/* {} */\n{proto}\n{{\n{gs}{}}}\n\n", comment(&f.name), self.out)
    }

    /// Hand the result of the function back: a scalar as the C result, a
    /// list or struct into the slot the caller gave. The value is computed
    /// before the call counts as ended, since it can call again.
    ///
    /// # Arguments
    ///
    /// * `value` - The C text of the result.
    /// * `ret` - The result kind.
    pub(crate) fn give_back(&mut self, value: &str, ret: Option<DataKind>)
    {
        let inner = self.func.is_some();
        if let Some(kind) = ret.filter(|k| is_blob(*k))
        {
            let size = self.shared.size(kind);
            self.line(&format!("zk_put_block(zk_ret, {value}, {size});"));
            do_if!(inner, self.line("ZK_LEAVE();"));
            return self.line("return;");
        }
        let held = match ret.filter(|_| inner)
        {
            Some(kind) => self.hold_value(kind, value),
            None => value.to_string(),
        };
        do_if!(inner, self.line("ZK_LEAVE();"));
        self.line(&format!("return {held};"));
    }

    /// Put a scalar value in a local of its own.
    ///
    /// # Arguments
    ///
    /// * `kind` - The kind of the value.
    /// * `value` - The C text of the value.
    ///
    /// # Returns
    ///
    /// The C name of the local.
    fn hold_value(&mut self, kind: DataKind, value: &str) -> String
    {
        let held = self.temp(kind);
        self.line(&format!("{held} = {value};"));
        held
    }

    /// Generate `main`: the arguments and the environment of the start
    /// block, the top-level statements, which set the globals and run the
    /// start block, then the exit status.
    ///
    /// # Returns
    ///
    /// The C text of `main.c`.
    fn main(mut self) -> String
    {
        let module = self.shared.module;
        self.line(&format!("zk_start(argc, argv, &{PROGRAM_TABLE});"));
        self.line("ZK_HERE();");
        do_if!(let Some(g) = module.host.args, {
            self.line(&format!("zk_text_list({}, argc, argv);", global_name(g)));
        });
        do_if!(let Some(g) = module.host.env, {
            self.line("int zk_envc = 0;");
            self.line("char **zk_env = zk_allowed_env(envp, &zk_envc);");
            self.line(&format!("zk_text_list({}, zk_envc, zk_env);", global_name(g)));
        });
        self.block(&module.main);
        let status = module.host.exit.map_or_else(
            || "0".into(),
            |g| format!("(int)(uint8_t){}", global_name(g)),
        );
        self.line(&format!("return zk_finish({status});"));
        // WASI starts a `main` of two parameters alone and keeps the
        // environment in `environ`.
        format!(
            "#include \"{KINDS_HEADER}\"\n\n#if defined(__wasi__)\nextern char \
             **environ;\nint main(int argc, char **argv)\n{{\n    char **envp = \
             environ;\n#else\nint main(int argc, char **argv, char \
             **envp)\n{{\n#endif\n    (void)envp;\n{}}}\n",
            self.out
        )
    }

    /// Generate `zk_lib_init` of a C lib: the top-level statements, which set
    /// the globals, with no drop of them at the end, since the globals live
    /// as long as the lib.
    ///
    /// # Returns
    ///
    /// The C text of `main.c`.
    fn lib_init(mut self) -> String
    {
        ret_if!(self.shared.options.isolated, self.isolated_init());
        self.line("ZK_HERE();");
        self.block(init_stmts(self.shared.module));
        format!(
            "#include \"{KINDS_HEADER}\"\n\nvoid zk_lib_init(void)\n{{\n{}}}\n",
            self.out
        )
    }

    /// Generate the globals of a lib of `--threads isolated`: the function
    /// that sets them in a new block of a thread (the top-level statements),
    /// the one that drops their values when the thread ends, `zk_lib_gs`,
    /// which gives the block of the calling thread and sets it on its first
    /// use there, and `zk_lib_init`, which sets the globals of the thread of
    /// the first call.
    ///
    /// # Returns
    ///
    /// The C text of `main.c`.
    fn isolated_init(mut self) -> String
    {
        let main = &self.shared.module.main;
        let init = init_stmts(self.shared.module);
        self.line("ZK_HERE();");
        self.block(init);
        let set = std::mem::take(&mut self.out);
        self.line("ZK_HERE();");
        self.block(&main[init.len()..]);
        let drop = std::mem::take(&mut self.out);
        format!(
            "#include \"{KINDS_HEADER}\"\n\nstatic const char zk_gs_mark = \
             0;\n\nstatic void zk_gs_set(zk_globals *zk_gs)\n{{\n{set}}}\n\nstatic \
             void zk_gs_drop(uint8_t *zk_block)\n{{\n    zk_globals *zk_gs = \
             (zk_globals *)zk_block;\n    (void)zk_gs;\n{drop}}}\n\nzk_globals \
             *zk_lib_gs(void)\n{{\n    int32_t zk_fresh = 0;\n    zk_globals *zk_gs = \
             (zk_globals *)zk_lib_globals(\n        (const uint8_t *)&zk_gs_mark, \
             sizeof(zk_globals), zk_gs_drop, &zk_fresh\n    );\n    if (zk_fresh) \
             zk_gs_set(zk_gs);\n    return zk_gs;\n}}\n\nvoid zk_lib_init(void) {{ \
             (void)zk_lib_gs(); }}\n"
        )
    }

    /// Generate a list of statements.
    ///
    /// # Arguments
    ///
    /// * `stmts` - The statements.
    pub(crate) fn block(&mut self, stmts: &[Stmt])
    {
        do_for!(s in stmts, self.stmt(s));
    }

    /// Generate a nested list of statements in braces.
    ///
    /// # Arguments
    ///
    /// * `stmts` - The statements.
    pub(crate) fn braced(&mut self, stmts: &[Stmt])
    {
        self.depth += 1;
        self.last_site = None;
        self.block(stmts);
        self.last_site = None;
        self.depth -= 1;
    }

    /// The site a check of the expression being written names, as C text:
    /// the site of the innermost expression, or `ZK_NO_SITE` outside an
    /// expression and in a build with no debug info, so the check stops at
    /// the site of the statement, as the VM does.
    ///
    /// # Returns
    ///
    /// The C text.
    pub(crate) fn check_site(&mut self) -> String
    {
        let span = self.expr_span.filter(|_| self.shared.options.debug_info);
        let site = span.and_then(|s| self.shared.site_of(s));
        site.map_or_else(|| "ZK_NO_SITE".to_string(), |n| format!("{n}u"))
    }

    /// Note the site of a statement in the frame of the call, in a build
    /// with debug info, unless the statement before it noted the same site.
    ///
    /// # Arguments
    ///
    /// * `span` - The source region of the statement.
    pub(crate) fn mark_site(&mut self, span: Span)
    {
        ret_if!(!self.shared.options.debug_info);
        let site = self.shared.site_of(span);
        ret_if!(site.is_none() || site == self.last_site);
        self.last_site = site;
        let site = site.unwrap_or(0);
        self.line_of(span);
        self.line(&format!("ZK_AT({site});"));
    }

    /// Write a `#line` that names the line of the source a span starts on, in
    /// a build with debug info: a debugger reads the lines of the C after it
    /// as that line.
    ///
    /// # Arguments
    ///
    /// * `span` - The source region.
    fn line_of(&mut self, span: Span)
    {
        ret_if!(!self.shared.options.debug_info);
        let Some((file, line, _)) = site_mark(&self.shared.files, span)
        else
        {
            return;
        };
        let path = self.shared.files.get(file as usize).map(|f| debug_path(f));
        do_if!(let Some(path) = path, self.line(&format!("#line {line} {}", c_string(&path))));
    }
}

/// The path of a source file a debugger opens: absolute, with `/` between
/// its parts, as `#line` and the line table of the native code name it.
///
/// # Arguments
///
/// * `file` - The source file.
///
/// # Returns
///
/// The path.
pub fn debug_path(file: &SourceFile) -> String
{
    let named = file.name.virtual_path_string();
    let whole = std::path::absolute(&named).map(|p| p.display().to_string());
    whole.unwrap_or(named).replace(std::path::MAIN_SEPARATOR, "/")
}

/// The rights the build grants, as C: the grant of each right, whether the
/// program can ask, and the words of its questions and its trap.
///
/// # Arguments
///
/// * `grants` - The rights.
///
/// # Returns
///
/// The C text.
fn grants_source(grants: &Grants, fields: &mut Vec<(&'static str, String)>) -> String
{
    // The listed rights, each with its place in `RIGHTS`.
    let rights =
        [(0, &grants.read), (1, &grants.write), (2, &grants.env), (4, &grants.run)];
    let mut out = String::new();
    let mut entries = Vec::new();
    for (n, grant) in rights
    {
        let (all, items) = match grant
        {
            Grant::None => (false, Vec::new()),
            Grant::All => (true, Vec::new()),
            Grant::Some(list) => (false, list.clone()),
        };
        let name = format!("zk_grant_items_{n}");
        let list = items.iter().map(|i| c_string(i)).collect::<Vec<_>>().join(", ");
        do_if!(
            !items.is_empty(),
            _ = writeln!(out, "static const char *const {name}[] = {{{list}}};")
        );
        let at = tern!(items.is_empty(), "NULL".to_string(), name);
        let right = RIGHTS[n];
        #[rustfmt::skip]
        entries.push(format!("[{right}] = {{.all = {}, .count = {}, .items = {at}}}", u8::from(all), items.len()));
    }
    let (ffi, right) = (u8::from(grants.ffi), RIGHTS[3]);
    entries.push(format!("[{right}] = {{.all = {ffi}, .count = 0, .items = NULL}}"));
    let _ = writeln!(
        out,
        "static const zk_grant zk_t_grants[ZK_RIGHT_COUNT] = {{{}}};",
        entries.join(", ")
    );
    fields.push(("grants", "zk_t_grants".into()));
    fields.push(("grant_prompt", u8::from(grants.prompt).to_string()));
    let all = table_texts();
    // The last permission text, past the rights, covers the whole environment.
    let names = RIGHTS.iter().copied().chain(["ZK_RIGHT_COUNT"]);
    let texts: Vec<String> = names
        .zip(&all.permission)
        .map(|(r, t)| format!("[{r}] = {}", c_string(t)))
        .collect();
    let _ = writeln!(
        out,
        "static const char *const zk_t_permission[ZK_RIGHT_COUNT + 1] = {{{}}};",
        texts.join(", ")
    );
    fields.push(("permission_text", "zk_t_permission".into()));
    let flags: Vec<String> = RIGHTS
        .iter()
        .zip(&all.flags)
        .map(|(r, t)| format!("[{r}] = {}", c_string(t)))
        .collect();
    let _ = writeln!(
        out,
        "static const char *const zk_t_flags[ZK_RIGHT_COUNT] = {{{}}};",
        flags.join(", ")
    );
    fields.push(("flag_text", "zk_t_flags".into()));
    out
}
