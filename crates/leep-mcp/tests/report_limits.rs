//! A conflict report bounded by `ReportLimits`, against a real in-process
//! `leep-server`: text left out past its budget and read back with
//! leep_read_file, clean paths cut and counted, paths past the names limit
//! counted and then named, a page at a time, by the refusal of
//! leep_resolve_and_land until everything is resolved and lands.

mod common;

use common::{call, config, start_server, text};
use leep_mcp::tools::ReportLimits;
use leep_mcp::Server;
use serde_json::{json, Value};

fn data(r: &Value) -> Value {
    assert_eq!(r["isError"], false, "{}", text(r));
    r["structuredContent"].clone()
}

fn side(i: usize, word: &str) -> String {
    format!("a{i}\n{word}\nc\n")
}

/// `main` with `n` files `f0.txt`.., changed on one line by the ref and
/// differently by the agent, who also adds `clean` new files. Returns the
/// conflict report.
fn conflicted(s: &Server, n: usize, clean: usize, theirs: impl Fn(usize) -> String) -> Value {
    let files = |f: &dyn Fn(usize) -> String| -> Vec<Value> {
        (0..n)
            .map(|i| json!({ "path": format!("f{i}.txt"), "content": f(i) }))
            .collect()
    };
    let base = data(&call(
        s,
        "leep_commit_and_land",
        json!({ "message": "base", "changes": files(&|i| side(i, "b")) }),
    ))["landed"]
        .as_str()
        .unwrap()
        .to_string();
    data(&call(
        s,
        "leep_commit_and_land",
        json!({ "base": base, "message": "ours", "changes": files(&|i| side(i, "ours")) }),
    ));
    let mut changes = files(&theirs);
    for i in 0..clean {
        changes.push(json!({ "path": format!("new/n{i:03}.txt"), "content": "n\n" }));
    }
    let r = call(
        s,
        "leep_commit_and_land",
        json!({ "base": base, "message": "theirs", "changes": changes }),
    );
    assert_eq!(r["isError"], true, "{}", text(&r));
    assert_eq!(r["structuredContent"]["status"], "conflict", "{}", text(&r));
    r
}

/// Past the text budget a conflict is named with its sizes and no text;
/// `read_sides` and its path read each side. The notice covers only the
/// text returned and says so. Clean paths are cut at 200 and counted.
#[test]
fn text_past_the_budget_is_named_and_read_back_with_leep_read_file() {
    let s = Server::new(config(&start_server())).with_report_limits(ReportLimits {
        // The first conflict always has its text; the second's sides and
        // merge (about 110 bytes) do not fit what is left.
        text: 150,
        named: 1_000,
        ..ReportLimits::default()
    });
    // A hidden character in every file the agent sends.
    let r = conflicted(&s, 3, 205, |i| side(i, "the\u{202e}irs"));
    let v = &r["structuredContent"];
    let items = v["conflicts"].as_array().unwrap();
    assert_eq!(items.len(), 3, "{v}");
    assert_eq!(v["conflict_count"], 3, "{v}");
    assert!(v.get("conflicts_not_named").is_none(), "{v}");
    assert_eq!(items[0]["path"], "f0.txt");
    assert!(items[0]["theirs"]["text"].is_string(), "{v}");
    assert!(items[0].get("text_left_out").is_none(), "{v}");
    for c in &items[1..] {
        assert_eq!(c["text_left_out"], true, "{v}");
        assert!(
            c["ours"]["text"].is_null() && c["merged_with_markers"].is_null(),
            "{v}"
        );
        assert_eq!(c["ours"]["size"], 10, "{v}");
    }
    // Each side of a conflict left out, read where the report says.
    let read = &v["read_sides"];
    assert_eq!(read["tool"], "leep_read_file");
    for (rev, want) in [
        ("ours", "ours"),
        ("theirs", "the\u{202e}irs"),
        ("base", "b"),
    ] {
        let got = call(
            &s,
            "leep_read_file",
            json!({ "rev": read[rev], "path": "f2.txt" }),
        );
        assert!(text(&got).contains(&side(2, want)), "{rev}: {}", text(&got));
    }
    // The notice, the item after the report, names the text returned
    // only, and says what it left out.
    let t = r["content"][1]["text"].as_str().unwrap_or_default();
    assert!(t.contains("f0.txt (theirs)"), "{t}");
    assert!(!t.contains("f1.txt (theirs)"), "{t}");
    assert!(
        t.contains("the text left out of this report (`text_left_out`) was not"),
        "{t}"
    );
    assert!(
        v["guidance"].as_str().unwrap().contains("leep_read_file"),
        "{v}"
    );
    // Clean paths as the merge's report has them.
    assert_eq!(v["clean_paths"].as_array().unwrap().len(), 200, "{v}");
    assert_eq!(v["clean_count"], 205, "{v}");
    assert!(
        v["guidance"]
            .as_str()
            .unwrap()
            .contains("`clean_paths` lists only the first 200 of the 205 cleanly merged paths"),
        "{v}"
    );
}

/// The budget counts text as it is sent, escaped: a conflict whose sides
/// fit by their sizes but not once escaped is named without its text. The
/// first conflict has its text, whatever it costs.
#[test]
fn text_is_counted_escaped_and_the_first_conflict_is_always_whole() {
    let s = Server::new(config(&start_server())).with_report_limits(ReportLimits {
        text: 1_600,
        named: 1_000,
        ..ReportLimits::default()
    });
    // f0 large, f1 about 900 bytes of quotes, each sent as two.
    let quotes = "\"".repeat(400);
    let r = conflicted(&s, 2, 0, |i| match i {
        0 => side(0, &"x".repeat(5_000)),
        _ => side(1, &quotes),
    });
    let v = &r["structuredContent"];
    let items = v["conflicts"].as_array().unwrap();
    assert_eq!(items[0]["path"], "f0.txt", "{v}");
    assert_eq!(
        items[0]["theirs"]["text"],
        side(0, &"x".repeat(5_000)),
        "{v}"
    );
    assert!(items[0].get("text_left_out").is_none(), "{v}");
    assert_eq!(items[1]["text_left_out"], true, "{v}");

    // By sizes alone f1 fits what is left after a small f0: it is the
    // escaping that leaves it out.
    let s = Server::new(config(&start_server())).with_report_limits(ReportLimits {
        text: 1_600,
        named: 1_000,
        ..ReportLimits::default()
    });
    let r = conflicted(&s, 2, 0, |i| match i {
        0 => side(0, "theirs"),
        _ => side(1, &quotes),
    });
    let v = &r["structuredContent"];
    let items = v["conflicts"].as_array().unwrap();
    assert!(items[0].get("text_left_out").is_none(), "{v}");
    assert_eq!(items[1]["text_left_out"], true, "{v}");
    assert_eq!(items[1]["theirs"]["size"], 406, "{v}");
}

/// A moved file whose text was left out: `start_from` reads the moved
/// side's new file, the guidance says to read it there, and the refusal
/// that names unresolved paths says the side moved it, and where.
#[test]
fn a_moved_file_left_out_is_read_at_start_from_and_named_as_moved() {
    let s = Server::new(config(&start_server())).with_report_limits(ReportLimits {
        text: 10,
        named: 1_000,
        ..ReportLimits::default()
    });
    let body = "one\ntwo\nthree\n";
    let to = "m/new\nname.txt";
    let base = data(&call(
        &s,
        "leep_commit_and_land",
        json!({ "message": "base", "changes": [
            { "path": "a.txt", "content": side(0, "b") },
            { "path": "m/old.txt", "content": body } ] }),
    ))["landed"]
        .clone();
    data(&call(
        &s,
        "leep_commit_and_land",
        json!({ "base": base, "message": "ours", "changes": [
            { "path": "a.txt", "content": side(0, "ours") },
            { "path": "m/old.txt", "delete": true },
            { "path": to, "content": body } ] }),
    ));
    let r = call(
        &s,
        "leep_commit_and_land",
        json!({ "base": base, "message": "theirs", "changes": [
            { "path": "a.txt", "content": side(0, "theirs") },
            { "path": "m/old.txt", "content": "one\ntwo\nthree\nfour\n" } ] }),
    );
    let v = &r["structuredContent"];
    assert_eq!(v["status"], "conflict", "{}", text(&r));
    let c = &v["conflicts"][1];
    assert_eq!(c["path"], "m/old.txt", "{v}");
    assert_eq!(c["text_left_out"], true, "{v}");
    assert!(c["ours"].is_null(), "{v}");
    assert_eq!(c["renamed"]["to"], to, "{v}");
    assert_eq!(
        c["start_from"],
        json!({ "path": to, "rev": v["onto"] }),
        "{v}"
    );
    let guidance = v["guidance"].as_str().unwrap();
    assert!(
        guidance.contains("read its new file at `start_from.path` and `start_from.rev`"),
        "{guidance}"
    );
    let moved = call(
        &s,
        "leep_read_file",
        json!({ "rev": c["start_from"]["rev"], "path": c["start_from"]["path"] }),
    );
    assert_eq!(text(&moved), body);
    let edit = call(
        &s,
        "leep_read_file",
        json!({ "rev": c["add_edit_of"]["rev"], "path": c["add_edit_of"]["path"] }),
    );
    assert_eq!(text(&edit), "one\ntwo\nthree\nfour\n");

    let t = text(&call(
        &s,
        "leep_resolve_and_land",
        json!({ "conflict_id": v["conflict_id"], "resolutions": [] }),
    ));
    assert!(
        t.contains(
            "\n- m/old.txt (base 14 bytes, ours moved to m/new\\nname.txt, theirs 19 bytes)"
        ),
        "{t}"
    );
}

/// Past the names limit the report names the first paths in path order and
/// counts the rest; each refusal of leep_resolve_and_land names the next
/// ones still unresolved, and once all are resolved the change lands.
/// Nothing lands while one is left.
#[test]
fn a_report_cut_at_the_names_limit_is_finished_a_page_at_a_time() {
    let s = Server::new(config(&start_server())).with_report_limits(ReportLimits {
        text: 1 << 20,
        named: 2,
        ..ReportLimits::default()
    });
    let r = conflicted(&s, 5, 0, |i| side(i, "theirs"));
    let v = &r["structuredContent"];
    let id = v["conflict_id"].as_str().unwrap().to_string();
    let onto = v["onto"].as_str().unwrap().to_string();
    let named: Vec<&str> = v["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    assert_eq!(named, ["f0.txt", "f1.txt"], "{v}");
    assert_eq!(v["conflict_count"], 5, "{v}");
    assert_eq!(v["conflicts_not_named"], 3, "{v}");
    let guidance = v["guidance"].as_str().unwrap();
    assert!(
        guidance.contains("better split into smaller changes"),
        "{guidance}"
    );
    assert!(guidance.contains("leep merge "), "{guidance}");

    let resolve = |upto: usize| {
        let resolutions: Vec<Value> = (0..upto)
            .map(|i| json!({ "path": format!("f{i}.txt"), "content": side(i, "both") }))
            .collect();
        call(
            &s,
            "leep_resolve_and_land",
            json!({ "conflict_id": id, "resolutions": resolutions, "message": "resolved" }),
        )
    };
    // None given: the first page.
    let t = text(&resolve(0));
    assert!(
        t.contains("5 of the 5 have none yet, the first 2 in path order:"),
        "{t}"
    );
    assert!(
        t.contains("\n- f0.txt (base 7 bytes, ours 10 bytes, theirs 12 bytes)"),
        "{t}"
    );
    assert!(t.contains("\n- f1.txt ("), "{t}");
    assert!(t.contains("and 3 more."), "{t}");
    // The named ones resolved: the next ones.
    let r = resolve(2);
    assert_eq!(r["isError"], true);
    let t = text(&r);
    assert!(
        t.contains("3 of the 5 have none yet, the first 2 in path order:"),
        "{t}"
    );
    assert!(
        t.contains("\n- f2.txt (") && t.contains("\n- f3.txt ("),
        "{t}"
    );
    assert!(!t.contains("f1.txt"), "{t}");
    let t = text(&resolve(4));
    assert!(t.contains("1 of the 5 have none yet:\n- f4.txt ("), "{t}");
    assert!(!t.contains("more."), "{t}");
    // Nothing landed on the way.
    let refs = data(&call(&s, "leep_refs", json!({})));
    assert_eq!(refs["refs"]["main"], onto);
    // All resolved: it lands.
    let done = data(&resolve(5));
    assert_eq!(done["status"], "landed", "{done}");
    for i in 0..5 {
        let got = call(&s, "leep_read_file", json!({ "path": format!("f{i}.txt") }));
        assert!(text(&got).contains(&side(i, "both")), "{}", text(&got));
    }
}
