use std::path::PathBuf;

use gen_lsp_types::Code;
use gen_lsp_types::Contents;
use gen_lsp_types::Position;
use gen_lsp_types::Range;
use gen_lsp_types::Uri;
use zakac_diagnostics::Edit;
use zakac_diagnostics::Fix;
use zakac_diagnostics::FixOrigin;
use zakac_lsp::actions::quick_fixes;
use zakac_lsp::check::Buffers;
use zakac_lsp::check::FileCheck;
use zakac_lsp::check::check_file;
use zakac_lsp::complete::completions;
use zakac_lsp::hints::call_hints;
use zakac_lsp::hover::hover;
use zakac_lsp::lines::LineIndex;
use zakac_lsp::names::definition;
use zakac_lsp::names::references;
use zakac_lsp::names::rename;
use zakac_lsp::outline::outline;
use zakac_lsp::tokens::TOKEN_KINDS;
use zakac_lsp::tokens::semantic_tokens;

/// A folder for the files of a test; nothing is written to it.
fn folder() -> PathBuf { std::env::temp_dir().join("zakac_lsp_tests") }

/// Check a file held open with `text`, beside the other open files.
fn check(name: &str, text: &str, buffers: Buffers) -> FileCheck
{
    let path = folder().join(name);
    let uri = Uri::from_file_path(&path).unwrap();
    check_file(&uri, &path, text, buffers)
}

/// The place of the `k`-th `needle` of `text`, counted from 0. A sample of the
/// repo is found by its words, not by its lines, so a format of the sample
/// leaves the test as it is.
fn nth(text: &str, needle: &str, k: usize) -> Position
{
    let off = text.match_indices(needle).nth(k).map(|(i, _)| i).unwrap();
    let line = text[..off].matches('\n').count();
    let start = text[..off].rfind('\n').map_or(0, |n| n + 1);
    let character = text[start..off].encode_utf16().count() as u32;
    Position { line: line as u32, character }
}

/// The line of `text` that starts with `prefix`, counted from 0.
fn line_starting(text: &str, prefix: &str) -> u32
{
    text.lines().position(|l| l.starts_with(prefix)).unwrap() as u32
}

/// The UTF-16 column of the first `needle` in line `line` of `text`.
fn column(text: &str, line: usize, needle: &str) -> u32
{
    let row = text.lines().nth(line).unwrap();
    row[..row.find(needle).unwrap()].encode_utf16().count() as u32
}

#[test]
fn line_index_counts_utf16_columns()
{
    let text = "ab\nကခ\n";
    let lines = LineIndex::new(text);
    let at = text.find('ခ').unwrap() as u32;
    assert_eq!(lines.position(at), Position { line: 1, character: 1 });
    assert_eq!(lines.offset(Position { line: 1, character: 1 }), at);
    assert_eq!(lines.offset(Position { line: 0, character: 99 }), 2);
}

#[test]
fn an_unknown_name_gets_its_code_and_range()
{
    let text = "ပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။\nမရှိသောအမည် ကို ပြသမည်။\nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    let file = check("unknown.zaka", text, Buffers::default());
    let found = &file.diagnostics[0];
    assert_eq!(found.code, Some(Code::String("ZK0301".into())));
    let start = Position {
        line: 1, character: column(text, 1, "မရှိသောအမည်")
    };
    assert_eq!(found.range.start, start);
}

#[test]
fn an_import_reads_the_unsaved_text()
{
    let lib = "အများသုံးနိုင်သော ကိန်းရှင် အကြိမ် သည် ကိန်းပြည့် တစ်ခု ဖြစ်၍ တန်ဖိုးသည် ကနဦးတန်ဖိုး \
               ဖြစ်ပါစေ။\nအများသုံးနိုင်သော ကိန်းရှင် အဆုံး သည် ကိန်းပြည့် တစ်ခု ဖြစ်၍ တန်ဖိုးသည် ကနဦးတန်ဖိုး \
               ဖြစ်ပါစေ။\n";
    let text = "\"lib/unsaved.zaka\" မှ အကြိမ် နှင့် အဆုံး တို့ကို ထည့်သွင်းမည်။\nပရိုဂရမ်သည် အောက်ပါတို့ကို \
                လုပ်ဆောင်မည်။\nအကြိမ် ကို ပြသမည်။\nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    let missing = check("main.zaka", text, Buffers::default());
    assert!(!missing.diagnostics.is_empty());
    let mut buffers = Buffers::default();
    buffers.open.insert(folder().join("lib").join("unsaved.zaka"), lib.into());
    let found = check("main.zaka", text, buffers);
    assert!(found.diagnostics.is_empty(), "{:?}", found.diagnostics);
}

#[test]
fn a_code_links_to_the_page_that_teaches_it()
{
    let text = "ပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။\nမရှိသောအမည် ကို ပြသမည်။\nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    let file = check("linked.zaka", text, Buffers::default());
    let link =
        file.diagnostics[0].code_description.as_ref().map(|d| d.href.to_string());
    let code = zakac_diagnostics::Code::UndeclaredName;
    // The build names a site origin through `ZAKA_SITE_ORIGIN`; without one the
    // page has no full address and the editor gets no link.
    let full = code.page_url().filter(|u| u.contains("://"));
    assert_eq!(link, full);
}

#[test]
fn comments_color_as_comments()
{
    let text = "// မှတ်ချက်\nပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။\nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    let file = check("comment.zaka", text, Buffers::default());
    let first = semantic_tokens(&file)[0];
    assert_eq!(TOKEN_KINDS[first.token_type as usize], "comment");
    assert_eq!((first.delta_line, first.delta_start), (0, 0));
    assert_eq!(first.length, "// မှတ်ချက်".encode_utf16().count() as u32);
}

#[test]
fn hover_gives_the_kind_of_a_variable()
{
    let text = include_str!("../../../samples/basics/text.zaka");
    let file = check("text.zaka", text, Buffers::default());
    let at = nth(text, " န ", 2);
    let found = hover(&file, Position { character: at.character + 1, ..at }).unwrap();
    let Contents::MarkupContent(content) = found.contents
    else
    {
        panic!("a hover holds markup")
    };
    assert!(content.value.starts_with("```zaka\nန: usize\n```"), "{}", content.value);
    assert!(content.value.contains("loop variable"), "{}", content.value);
    assert!(content.value.contains("size = 8, align = 8"), "{}", content.value);
}

/// The markdown of the hover at the first `needle` of line `line`.
fn hover_text(file: &FileCheck, text: &str, line: usize, needle: &str) -> String
{
    let found = hover(file, at(text, line, needle)).expect("a hover");
    let Contents::MarkupContent(content) = found.contents
    else
    {
        panic!("a hover holds markup")
    };
    content.value
}

#[test]
fn hover_on_a_kind_name_gives_the_kind_and_its_doc()
{
    let text = "ပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။
ကိန်းရှင် က သည် ၃၂ ဘစ် ကိန်းပြည့် တစ်ခု ဖြစ်၍ တန်ဖိုးသည် ၁ ဖြစ်ပါစေ။
ကိန်းရှင် ခ သည် ကိန်းပြည့် စာရင်း တစ်ခု ဖြစ်၍ တန်ဖိုးသည် [၁] ဖြစ်ပါစေ။
ပရိုဂရမ် ပြီးဆုံးပါပြီး။
";
    let file = check("kinds.zaka", text, Buffers::default());
    let int = hover_text(&file, text, 1, "ကိန်းပြည့်");
    assert!(int.starts_with("```zaka\ni32\n```"), "{int}");
    assert!(int.contains("an integer"), "{int}");
    let list = hover_text(&file, text, 2, "စာရင်း");
    assert!(list.contains("a list"), "{list}");
}

#[test]
fn hover_on_a_preposition_names_the_parameter_it_marks()
{
    let text = "ရေး ဟူသော လုပ်ဆောင်ချက် သည်
စာ ဟူသော စာသား တစ်ခု ကို ဝိဘတ် \"ကို\" ကို သုံး၍ လည်းကောင်း နေရာ ဟူသော စာသား တစ်ခု ကို ဝိဘတ် \"သို့\" ကို သုံး၍ \
                လည်းကောင်း လက်ခံပြီး
အောက်ပါတို့ကို လုပ်ဆောင်မည်။
\"{နေရာ}: {စာ}\" ဟု ပြသမည်။
လုပ်ဆောင်စရာများ ပြီးဆုံးပါပြီး။
ပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။
\"က\" ကို \"ခ\" သို့ ရေး မည်။
ပရိုဂရမ် ပြီးဆုံးပါပြီး။
";
    let file = check("prepositions.zaka", text, Buffers::default());
    let to = hover_text(&file, text, 6, "သို့");
    assert!(to.contains("the preposition of the parameter နေရာ"), "{to}");
    assert!(to.contains("ရေး"), "{to}");
}

#[test]
fn hover_on_a_phrase_names_it()
{
    let text = "ရှင်း ဟူသော လုပ်ဆောင်ချက် သည်
အစ စကားစု \"ဖန်သားပြင်ကို\" နှင့် အဆုံး စကားစု \"အားလုံး\" တို့ကို သုံး၍
အောက်ပါတို့ကို လုပ်ဆောင်မည်။
\"ရှင်းပြီ\" ဟု ပြသမည်။
လုပ်ဆောင်စရာများ ပြီးဆုံးပါပြီး။
ပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။
ဖန်သားပြင်ကို အားလုံး ရှင်း မည်။
ပရိုဂရမ် ပြီးဆုံးပါပြီး။
";
    let file = check("phrases.zaka", text, Buffers::default());
    let start = hover_text(&file, text, 6, "ဖန်သားပြင်ကို");
    assert!(start.contains("the starting phrase of the call"), "{start}");
    let end = hover_text(&file, text, 6, "အားလုံး");
    assert!(end.contains("the ending phrase of the call"), "{end}");
}

#[test]
fn a_module_needs_no_start_block()
{
    let text = include_str!("../../../samples/modules/lib/point.zaka");
    let found = check("point.zaka", text, Buffers::default());
    assert!(found.diagnostics.is_empty(), "{:?}", found.diagnostics);
}

#[test]
fn a_program_with_no_start_block_is_reported()
{
    let text = "ကိန်းရှင် က သည် ကိန်းပြည့် တစ်ခု ဖြစ်ပါစေ။\n";
    let found = check("nostart.zaka", text, Buffers::default());
    let codes: Vec<_> = found.diagnostics.iter().map(|d| d.code.clone()).collect();
    assert!(codes.contains(&Some(Code::String("ZK0327".into()))), "{codes:?}");
}

/// The point module and a program that imports it, both open.
fn points() -> (FileCheck, &'static str)
{
    let lib = include_str!("../../../samples/modules/lib/point.zaka");
    let text = include_str!("../../../samples/modules/points.zaka");
    let mut buffers = Buffers::default();
    buffers.open.insert(folder().join("lib").join("point.zaka"), lib.into());
    (check("points.zaka", text, buffers), text)
}

/// The position of the first `needle` on line `line` of `text`.
fn at(text: &str, line: usize, needle: &str) -> Position
{
    Position { line: line as u32, character: column(text, line, needle) }
}

#[test]
fn a_local_goes_to_its_declaration()
{
    let text = include_str!("../../../samples/basics/text.zaka");
    let file = check("text.zaka", text, Buffers::default());
    let use_at = nth(text, " န ", 4);
    let found =
        definition(&file, Position { character: use_at.character + 1, ..use_at })
            .unwrap();
    assert_eq!(found.range.start, nth(text, "န ", 0));
}

#[test]
fn an_imported_function_goes_to_its_file()
{
    let (file, text) = points();
    let found = definition(&file, nth(text, "ရွှေ့", 1)).unwrap();
    assert!(found.uri.path().ends_with("lib/point.zaka"), "{}", found.uri);
}

#[test]
fn a_struct_name_and_a_field_go_to_their_declarations()
{
    let (file, text) = points();
    let kind = definition(&file, nth(text, "နေရာ", 1)).unwrap();
    let field = definition(&file, nth(text, "x အနေဖြင့် ၃", 0)).unwrap();
    assert!(kind.uri.path().ends_with("lib/point.zaka"));
    assert_eq!((kind.range.start.line, field.range.start.line), (2, 3));
}

#[test]
fn references_reach_each_file()
{
    let (file, text) = points();
    let found = references(std::iter::once(&file), &file, nth(text, "ရွှေ့", 1), true);
    let in_lib = found.iter().filter(|l| l.uri.path().ends_with("lib/point.zaka"));
    assert_eq!(in_lib.count(), 1, "{found:?}");
    assert!(found.len() >= 3, "{found:?}");
}

#[test]
fn a_rename_to_a_reserved_word_is_refused()
{
    let (file, text) = points();
    let pos = nth(text, "ရွှေ့", 1);
    assert!(rename(std::iter::once(&file), &file, pos, "ပြီးဆုံးပါပြီး").is_err());
    let edit = rename(std::iter::once(&file), &file, pos, "ရွှေ့ပါ").unwrap();
    assert_eq!(edit.changes.unwrap().len(), 2);
}

#[test]
fn the_outline_holds_the_functions_and_the_start_block()
{
    let text = include_str!("../../../samples/basics/text.zaka");
    let file = check("text.zaka", text, Buffers::default());
    let names: Vec<String> = outline(&file).into_iter().map(|s| s.name).collect();
    assert_eq!(names, ["ကွက်လပ်ရေ", "ပရိုဂရမ်"]);
}

#[test]
fn completion_offers_reserved_words_and_declared_names()
{
    let (file, text) = points();
    let labels: Vec<String> = completions(Some(&file), nth(text, "နှစ်ထပ်", 3))
        .into_iter()
        .map(|c| c.label)
        .collect();
    assert!(labels.iter().any(|l| l == "ပရိုဂရမ်"));
    assert!(labels.iter().any(|l| l == "နှစ်ထပ်"));
}

#[test]
fn completion_offers_a_call_written_as_a_sentence()
{
    let text = "ဖတ် ဟူသော လုပ်ဆောင်ချက် သည်
အစ စကားစု \"ဖိုင်\" နှင့် အဆုံး စကားစု \"စာကို\" တို့ကို သုံး၍
လမ်း ဟူသော စာသား တစ်ခု ကို ဝိဘတ် \"ထဲမှ\" ကို သုံး၍ လက်ခံပြီး
အောက်ပါတို့ကို လုပ်ဆောင်ကာ စာသား တစ်ခု ကို ပြန်ပေးမည်။
လမ်း ကို ပြန်ပေးမည်။
လုပ်ဆောင်စရာများ ပြီးဆုံးပါပြီး။
ပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။
\"a\" ကို ပြသမည်။
ပရိုဂရမ် ပြီးဆုံးပါပြီး။
";
    let file = check("sentences.zaka", text, Buffers::default());
    let found = completions(Some(&file), Position { line: 7, character: 0 });
    let item = found.iter().find(|c| c.label == "ဖိုင် … ထဲမှ စာကို ဖတ် သည့် ရလဒ်");
    let item = item.expect("the sentence of ဖတ်");
    assert_eq!(item.insert_text.as_deref(), Some("ဖိုင် ${1:လမ်း} ထဲမှ စာကို ဖတ် သည့် ရလဒ်"));
    let head = hover_text(&file, text, 0, "ဖတ်");
    assert!(head.contains("ဖတ် {ဖိုင် … စာကို}"), "{head}");
}

#[test]
fn an_alias_goes_to_its_declaration()
{
    let text = include_str!("../../../samples/structs/aliases.zaka");
    let file = check("aliases.zaka", text, Buffers::default());
    let found = definition(&file, nth(text, "ကျောင်းသား", 2)).unwrap();
    assert_eq!(found.range.start, nth(text, "ကျောင်းသား", 0));
}

#[test]
fn a_constant_above_its_declaration_goes_to_it()
{
    let text = "ကိန်းရှင် အမှတ်များ သည် အကွက် အရေ ခုရှိသော ကိန်းပြည့် စာရင်း တစ်ခု ဖြစ်ပါစေ။\nကိန်းသေ အရေ \
                သည် ၃ ဖြစ်ပါစေ။\nပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။\nအမှတ်များ ကို ပြသမည်။\nပရိုဂရမ် \
                ပြီးဆုံးပါပြီး။\n";
    let file = check("soon.zaka", text, Buffers::default());
    let found = definition(&file, at(text, 0, "အရေ")).unwrap();
    assert_eq!(found.range.start, at(text, 1, "အရေ"));
}

#[test]
fn completion_keeps_to_the_scope_at_the_cursor()
{
    let text = include_str!("../../../samples/basics/text.zaka");
    let file = check("text.zaka", text, Buffers::default());
    let names = |line| -> Vec<String> {
        let found = completions(Some(&file), Position { line, character: 0 });
        let names = found.into_iter().filter(|c| c.detail.is_none());
        names.map(|c| c.label).collect()
    };
    let in_loop = line_starting(text, "အကယ်၍ စာ ၏ အကွက် န ");
    let at_end = line_starting(text, "နှုတ်ခွန်း ကို ပြသမည်။");
    assert_eq!(names(in_loop), ["ကွက်လပ်ရေ", "စာ", "န", "အဖြေ"]);
    assert_eq!(names(at_end), ["ကွက်လပ်ရေ", "နှုတ်ခွန်း"]);
}

/// The labels completion offers at the end of line `line` of `text`.
fn offered_at_end(text: &str, line: usize) -> Vec<String>
{
    let file = check("writing.zaka", text, Buffers::default());
    let row = text.lines().nth(line).unwrap();
    let pos =
        Position { line: line as u32, character: row.encode_utf16().count() as u32 };
    completions(Some(&file), pos).into_iter().map(|c| c.label).collect()
}

#[test]
fn completion_after_ei_offers_the_fields_of_a_chain()
{
    let text = "နေရာ ဟူသော ဒေတာအစုအဝေးတွင် x ဟူသော ကိန်းပြည့် တစ်ခု နှင့် y ဟူသော ကိန်းပြည့် တစ်ခု \
                တို့ပါဝင်သည်။\nလူ ဟူသော ဒေတာအစုအဝေးတွင် အသက် ဟူသော ကိန်းပြည့် တစ်ခု နှင့် အိမ် ဟူသော နေရာ တစ်ခု \
                တို့ပါဝင်သည်။\nပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။\nကိန်းရှင် က သည် လူ တစ်ခု ဖြစ်ပါစေ။\nက ၏ \
                \nက ၏ အိမ် ၏ \nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    assert_eq!(offered_at_end(text, 4), ["အသက်", "အိမ်"]);
    assert_eq!(offered_at_end(text, 5), ["x", "y"]);
}

/// The fields of a struct based on another: its own first, then those of
/// its part, and never the part itself.
#[test]
fn completion_after_ei_offers_the_fields_of_parts()
{
    let text = "လူ ဟူသော ဒေတာအစုအဝေးတွင် နာမည် ဟူသော စာသား တစ်ခု ပါဝင်သည်။\nကျောင်းသား ဟူသော \
                ဒေတာအစုအဝေး သည် လူ ကို အခြေခံသော ဒေတာအစုအဝေး ဖြစ်၍ ၎င်းတွင် ကျောင်း ဟူသော စာသား \
                တစ်ခု ပါဝင်သည်။\nပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။\nကိန်းရှင် က သည် ကျောင်းသား တစ်ခု \
                ဖြစ်ပါစေ။\nက ၏ \nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    assert_eq!(offered_at_end(text, 4), ["ကျောင်း", "နာမည်"]);
}

#[test]
fn completion_after_among_offers_the_members()
{
    let text = "အရောင် ဟူသော ဒေတာအမျိုးအစားကွဲတွင် နီ၊ ဝါ နှင့် စိမ်း တို့ပါဝင်သည်။\nပရိုဂရမ်သည် အောက်ပါတို့ကို \
                လုပ်ဆောင်မည်။\nကိန်းရှင် က သည် အရောင်များထဲမှ \nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    assert_eq!(offered_at_end(text, 2), ["နီ", "ဝါ", "စိမ်း"]);
}

#[test]
fn a_kind_from_a_value_gives_fields_while_a_line_does_not_parse()
{
    let lib = include_str!("../../../samples/modules/lib/point.zaka");
    let text = "\"lib/point.zaka\" မှ နေရာ နှင့် ရွှေ့ တို့ကို ထည့်သွင်းမည်။\nပရိုဂရမ်သည် အောက်ပါတို့ကို \
                လုပ်ဆောင်မည်။\nကိန်းရှင် က သည် နေရာ တစ်ခု ဖြစ်ပါစေ။\nကိန်းရှင် ခ သည် ရွှေ့ ဟူသော \
                လုပ်ဆောင်ချက်ကို က နှင့် က တို့ဖြင့် လုပ်ဆောင်သော ရလဒ် ဖြစ်ပါစေ။\nခ ၏ \nပရိုဂရမ် \
                ပြီးဆုံးပါပြီး။\n";
    let mut buffers = Buffers::default();
    buffers.open.insert(folder().join("lib").join("point.zaka"), lib.into());
    let file = check("value.zaka", text, buffers);
    let pos = Position { line: 4, character: "ခ ၏ ".encode_utf16().count() as u32 };
    let labels: Vec<String> =
        completions(Some(&file), pos).into_iter().map(|c| c.label).collect();
    assert_eq!(labels, ["x", "y"]);
}

#[test]
fn completion_after_ei_goes_through_list_cells()
{
    let text = "နေရာ ဟူသော ဒေတာအစုအဝေးတွင် x ဟူသော ကိန်းပြည့် တစ်ခု နှင့် y ဟူသော ကိန်းပြည့် တစ်ခု \
                တို့ပါဝင်သည်။\nလူ ဟူသော ဒေတာအစုအဝေးတွင် အသက် ဟူသော ကိန်းပြည့် တစ်ခု နှင့် အိမ် ဟူသော နေရာ တစ်ခု \
                တို့ပါဝင်သည်။\nပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။\nကိန်းရှင် လူများ သည် အကွက် ၃ ခုရှိသော လူ \
                စာရင်း တစ်ခု ဖြစ်ပါစေ။\nကိန်းရှင် n သည် ၁ ဖြစ်ပါစေ။\nလူများ ၏ အကွက် n + ၁ ၏ \
                \nလူများ ၏ နောက်ဆုံးအကွက် ၏ အိမ် ၏ \nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    assert_eq!(offered_at_end(text, 5), ["အသက်", "အိမ်"]);
    assert_eq!(offered_at_end(text, 6), ["x", "y"]);
}

#[test]
fn hover_shows_the_doc_lines_above_a_declaration()
{
    let text = include_str!("../../../samples/lists/sort.zaka");
    let file = check("sort.zaka", text, Buffers::default());
    let line = text.lines().position(|l| l.contains("အစဉ်လိုက်စီ ဟူသော လုပ်ဆောင်ချက်ကို")).unwrap();
    let found = hover(&file, at(text, line, "အစဉ်လိုက်စီ")).unwrap();
    let Contents::MarkupContent(content) = found.contents
    else
    {
        panic!("a hover holds markup")
    };
    assert!(
        content.value.contains("\n---\n\nစာရင်းကို ငယ်စဉ်ကြီးလိုက် စီသည်"),
        "{}",
        content.value
    );
    assert!(!content.value.contains("ပူဖောင်း"), "{}", content.value);
}

/// A program with a function that can change its first parameter, and an
/// unsafe function that takes a block over.
const MARKED: &str = "တိုး ဟူသော လုပ်ဆောင်ချက် သည်
က ဟူသော ကိန်းပြည့် တစ်ခု ကို ဒေတာ ပြောင်းလဲရန် လည်းကောင်း ခ ဟူသော ကိန်းပြည့် တစ်ခု ကို လည်းကောင်း လက်ခံပြီး
အောက်ပါတို့ကို လုပ်ဆောင်မည်။
က ကို က + ခ ဟု ထားမည်။
လုပ်ဆောင်စရာများ ပြီးဆုံးပါပြီး။
ရှင်း ဟူသော စိတ်မချရသော လုပ်ဆောင်ချက် သည်
ပ ဟူသော ကိန်းပြည့် လိပ်စာ တစ်ခု ကို အပိုင်အနေဖြင့် လက်ခံပြီး
အောက်ပါတို့ကို လုပ်ဆောင်မည်။
လိပ်စာ ပ ရှိ မင်မိုရီကို ပြန်လည်စွန့်လွှတ်မည်။
လုပ်ဆောင်စရာများ ပြီးဆုံးပါပြီး။
ပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။
ကိန်းရှင် န သည် ၁ ဖြစ်ပါစေ။
တိုး ဟူသော လုပ်ဆောင်ချက်ကို န နှင့် ၂ တို့ဖြင့် လုပ်ဆောင်မည်။
ပရိုဂရမ် ပြီးဆုံးပါပြီး။
";

#[test]
fn call_hints_mark_the_arguments_a_call_can_change()
{
    let file = check("marked.zaka", MARKED, Buffers::default());
    assert!(file.diagnostics.is_empty(), "{:?}", file.diagnostics);
    let found = call_hints(&file);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].position, at(MARKED, 12, "န နှင့်"));
}

#[test]
fn hover_shows_the_marks_of_a_function_and_its_parameters()
{
    let file = check("marked.zaka", MARKED, Buffers::default());
    let text = |pos| {
        let Some(Contents::MarkupContent(c)) = hover(&file, pos).map(|h| h.contents)
        else
        {
            panic!("a hover holds markup")
        };
        c.value
    };
    let edit = text(at(MARKED, 0, "တိုး"));
    assert!(edit.contains("က: ဒေတာ ပြောင်းလဲရန် isize"), "{edit}");
    let owned = text(at(MARKED, 5, "ရှင်း"));
    assert!(owned.starts_with("```zaka\nစိတ်မချရသော လုပ်ဆောင်ချက် ရှင်း"), "{owned}");
    assert!(owned.contains("ပ: အပိုင်အနေဖြင့် isize*"), "{owned}");
}

/// A function of the stdlib goes to a replica of its module in the cache
/// folder, and the replica reads as the module, with no diagnostic.
#[test]
fn a_stdlib_function_goes_to_a_replica_of_its_module()
{
    let text = "\"စံကား/အဝင်အထွက်\" မှ စာကြောင်းတစ်ကြောင်းဖတ် နှင့် စံပြုအဝင် တို့ကို ထည့်သွင်းမည်။\n\nပရိုဂရမ်သည် \
                အောက်ပါတို့ကို လုပ်ဆောင်မည်။\nကိန်းရှင် လိုင်း သည် စံပြုအဝင် မှ စာကြောင်းတစ်ကြောင်းဖတ် သည့် ရလဒ် \
                ဖြစ်ပါစေ။\nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    let file = check("stdcopy.zaka", text, Buffers::default());
    let found = definition(&file, at(text, 3, "စာကြောင်းတစ်ကြောင်းဖတ် သည့်")).unwrap();
    let path = found.uri.to_file_path().unwrap();
    assert!(path.ends_with("io.zaka"), "{path:?}");
    let replica = std::fs::read_to_string(&path).unwrap();
    let uri = Uri::from_file_path(&path).unwrap();
    let opened = check_file(&uri, &path, &replica, Buffers::default());
    let codes: Vec<_> = opened.diagnostics.iter().map(|d| d.code.clone()).collect();
    assert!(codes.is_empty(), "{codes:?}");
}

#[test]
fn each_fix_of_a_diagnostic_becomes_a_quick_fix()
{
    let text = "ပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။\nမရှိသောအမည် ကို ပြသမည်။\nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    let mut file = check("fixes.zaka", text, Buffers::default());
    let checked = file.checked.as_mut().unwrap();
    let found = checked.diagnostics.remove(0);
    let span = found.span;
    let mut found = found.with_fix("write က", span, "က");
    let edit = Edit::builder().span(span).text("ခ").build();
    let second = Fix::builder().message("write ခ").edits(vec![edit]);
    found.fixes.push(second.origin(FixOrigin::Rule).build());
    checked.diagnostics.insert(0, found);
    let range = file.diagnostics[0].range;
    let actions = quick_fixes(&file, range);
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].title, "write က");
    assert_eq!(actions[0].is_preferred, Some(true));
    assert_eq!(actions[1].title, "write ခ");
    assert_eq!(actions[1].is_preferred, Some(false));
    let changes = actions[0].edit.as_ref().unwrap().changes.as_ref().unwrap();
    let edits = changes.get(&file.uri).unwrap();
    assert_eq!(edits[0].range, range);
    assert_eq!(edits[0].new_text, "က");
    let first_line = Range {
        start: Position { line: 0, character: 0 },
        end: Position { line: 0, character: 1 },
    };
    assert!(quick_fixes(&file, first_line).is_empty());
}

#[test]
fn a_misspelled_name_gets_the_closest_name_as_a_quick_fix()
{
    let text = "ပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။\nကိန်းရှင် အရေအတွက် သည် ကိန်းပြည့် တစ်ခု ဖြစ်၍ တန်ဖိုးသည် ၂ \
                ဖြစ်ပါစေ။\nအရေအတက် ကို ပြသမည်။\nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    let file = check("misspelled.zaka", text, Buffers::default());
    let shown = file.diagnostics.iter().find(|d| d.range.start.line == 2).unwrap();
    let actions = quick_fixes(&file, shown.range);
    let edit = actions[0].edit.as_ref().unwrap().changes.as_ref().unwrap();
    assert_eq!(edit.get(&file.uri).unwrap()[0].new_text, "အရေအတွက်");
}

#[test]
fn a_project_that_allows_the_spoken_spellings_checks_them_clean()
{
    use zakac_diagnostics::lint::LintLevel;
    use zakac_diagnostics::lint::LintLevels;

    let text = "ပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မယ်။\n\"က\" ဟု ပြသမယ်။\nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    let spoken = |file: &FileCheck| {
        file.diagnostics
            .iter()
            .filter(|d| d.code == Some(Code::String("ZK0510".into())))
            .count()
    };
    assert_eq!(spoken(&check("spoken.zaka", text, Buffers::default())), 2);
    let lint = LintLevels::default().with("spoken", LintLevel::Off).unwrap();
    let allowed = check("spoken.zaka", text, Buffers { lint, ..Buffers::default() });
    assert_eq!(spoken(&allowed), 0);
}

/// Formatting gives one edit that replaces the whole text, none for a file
/// already formatted, and nothing for a file that does not parse.
#[test]
fn formatting_replaces_the_whole_text()
{
    let rough = include_str!("../../zakac_formatter/tests/inputs/hello.zaka");
    let clean = include_str!("../../zakac_formatter/tests/expected/hello.zaka");
    let options = zakac_formatter::FmtOptions::default();
    let file = check("rough.zaka", rough, Buffers::default());
    let edits = zakac_lsp::format::formatting(&file, &options).unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].new_text, clean);
    assert_eq!(edits[0].range.end, file.lines.position(rough.len() as u32));
    let file = check("clean.zaka", clean, Buffers::default());
    assert_eq!(zakac_lsp::format::formatting(&file, &options), Some(Vec::new()));
    let broken = "ပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။\n";
    let file = check("broken.zaka", broken, Buffers::default());
    assert_eq!(zakac_lsp::format::formatting(&file, &options), None);
}

/// A session as the worker of the browser drives it, with the defaults of a
/// project.
fn session() -> zakac_lsp::session::Session
{
    zakac_lsp::session::Session::new(|_| Default::default(), |_| Default::default())
}

/// The URI of a file of the test folder, as JSON text.
fn uri_of(name: &str) -> String
{
    Uri::from_file_path(folder().join(name)).unwrap().to_string()
}

/// The message that opens a file.
fn did_open(name: &str, text: &str) -> serde_json::Value
{
    serde_json::json!({ "jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {
        "textDocument": { "uri": uri_of(name), "languageId": "zaka", "version": 1,
            "text": text } } })
}

#[test]
fn a_session_answers_initialize_and_unknown_methods()
{
    let mut s = session();
    let init = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "capabilities": {} } });
    let sent = s.message(init);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["id"], 1);
    assert_eq!(sent[0]["result"]["capabilities"]["hoverProvider"], true);
    let odd = serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "zaka/none" });
    let sent = s.message(odd);
    assert_eq!(sent[0]["error"]["code"], zakac_lsp::session::METHOD_NOT_FOUND);
}

#[test]
fn a_session_sends_the_diagnostics_of_an_opened_file()
{
    let text = "ပရိုဂရမ်သည် အောက်ပါတို့ကို လုပ်ဆောင်မည်။\nမရှိသောအမည် ကို ပြသမည်။\nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    let sent = session().message(did_open("session.zaka", text));
    let note = sent.iter().find(|m| m["method"] == "textDocument/publishDiagnostics");
    let note = note.expect("diagnostics");
    assert_eq!(note["params"]["uri"], uri_of("session.zaka"));
    assert_eq!(note["params"]["diagnostics"][0]["code"], "ZK0301");
}

#[test]
fn a_session_reads_an_import_from_the_files_the_client_gave()
{
    let lib = "အများသုံးနိုင်သော ကိန်းရှင် အကြိမ် သည် ကိန်းပြည့် တစ်ခု ဖြစ်၍ တန်ဖိုးသည် ကနဦးတန်ဖိုး \
               ဖြစ်ပါစေ။\n";
    let text = "\"lib/given.zaka\" မှ အကြိမ် ကို ထည့်သွင်းမည်။\nပရိုဂရမ်သည် အောက်ပါတို့ကို \
                လုပ်ဆောင်မည်။\nအကြိမ် ကို ပြသမည်။\nပရိုဂရမ် ပြီးဆုံးပါပြီး။\n";
    let mut s = session();
    let files = serde_json::json!({ "jsonrpc": "2.0", "method": "zaka/files", "params": {
        "files": [{ "uri": uri_of("lib/given.zaka"), "text": lib }] } });
    let given = s.message(files);
    assert!(given.is_empty(), "a given file is not checked on its own: {given:?}");
    let sent = s.message(did_open("given_main.zaka", text));
    let note = sent.iter().find(|m| m["params"]["uri"] == uri_of("given_main.zaka"));
    let diagnostics = &note.expect("diagnostics")["params"]["diagnostics"];
    assert_eq!(diagnostics.as_array().map(Vec::len), Some(0), "{diagnostics}");
}
