use super::*;
use std::path::PathBuf;

fn file(front: &str) -> String {
    format!("---\n{front}\n---\nBody of it.\n")
}

fn good(front: &str) -> Skill {
    parse(&file(front), "folder").unwrap_or_else(|reason| panic!("{front:?}: {reason:?}"))
}

#[test]
fn the_front_matter_forms_that_are_read() {
    let base = "name: revenue\ndescription: ";
    for (value, expected) in [
        ("How revenue is counted", "How revenue is counted"),
        ("How revenue is counted # a comment", "How revenue is counted"),
        ("Rules: how we count", "Rules: how we count"),
        ("\"A \\\"quoted\\\" \\u00e9 value\"", "A \"quoted\" é value"),
        ("'It''s quoted' # after", "It's quoted"),
        ("Use when the user asks\n  about revenue\n  or refunds.", "Use when the user asks about revenue or refunds."),
        (">\n  Folded over\n  two lines.\n\n  And a third.", "Folded over two lines. And a third."),
        (">-\n  Folded, stripped.", "Folded, stripped."),
        ("|\n  Literal\n    lines # kept", "Literal lines # kept"),
        ("\"Quoted over\n  two lines\"", "Quoted over two lines"),
    ] {
        let skill = good(&format!("{base}{value}"));
        assert_eq!(skill.description, expected, "{value:?}");
        assert_eq!(skill.name, "revenue");
        assert!(skill.kinds.is_empty());
    }
    for list in [
        "[postgres, mongodb]",
        "[ \"postgresql\", 'mongodb', ]",
        "[PostgreSQL,\n  mongodb]",
        "\n  - postgres\n  - mongodb",
        "\n- postgres\n# of the old store\n- \"mongodb\"",
        "# which\n  - postgres # ours\n\n  - mongodb",
    ] {
        let skill = good(&format!("name: a\ndescription: b\ndatabases: {list}"));
        assert_eq!(
            skill.kinds,
            [ConnectionKind::PostgreSql, ConnectionKind::MongoDb],
            "{list:?}"
        );
    }
    assert_eq!(
        good("name: a\ndescription: b\ndatabases: [sqlserver]").kinds,
        [ConnectionKind::Mssql]
    );
    // Unknown keys, nested ones and lists included, are ignored.
    let skill = good(
        "# head\nname: \"a-1\"\nlicense: MIT\nmetadata:\n  author: me\n  tags: [x]\n\
         allowed-tools:\n- Read\n# between\n- Write\ndescription: b",
    );
    assert_eq!((skill.name.as_str(), skill.description.as_str()), ("a-1", "b"));
}

#[test]
fn a_byte_order_mark_and_crlf_line_ends_are_taken() {
    let text = "\u{feff}---\r\nname: a\r\ndescription: >\r\n  one\r\n  two\r\n---\r\n\r\nFirst.\r\nSecond.\r\n";
    let skill = parse(text, "f").unwrap();
    assert_eq!(skill.description, "one two");
    assert_eq!(&*skill.body, "First.\nSecond.");
}

#[test]
fn files_that_cannot_be_used_say_why() {
    let long_name = "a".repeat(MAX_NAME_CHARS + 1);
    let long = "d".repeat(MAX_DESCRIPTION_CHARS + 1);
    let cases: Vec<(String, Reason)> = vec![
        ("Just Markdown.".into(), Reason::NoFrontMatter),
        ("".into(), Reason::NoFrontMatter),
        ("---\nname: a\ndescription: b\n".into(), Reason::UnclosedFrontMatter),
        (file("description: b"), Reason::MissingName),
        (file("name:\ndescription: b"), Reason::MissingName),
        (file("name: a"), Reason::MissingDescription),
        (file("name: a\ndescription: \"  \""), Reason::MissingDescription),
        (file("name: Revenue\ndescription: b"), Reason::BadName),
        (file("name: a_b\ndescription: b"), Reason::BadName),
        (file(&format!("name: {long_name}\ndescription: b")), Reason::BadName),
        (file(&format!("name: a\ndescription: {long}")), Reason::DescriptionTooLong),
        (file("name: a\ndescription: b\ndatabases: postgres"), Reason::BadDatabases),
        (file("name: a\ndescription: b\ndatabases: []"), Reason::BadDatabases),
        (file("name: a\ndescription: b\ndatabases: [postgres"), Reason::BadDatabases),
        (
            file("name: a\ndescription: b\ndatabases: [postgres, nope]"),
            Reason::UnknownDatabase("nope".into()),
        ),
        (file("name: a\ndescription: b\nwhat"), Reason::BadLine("what".into())),
        (file("name: a\ndescription: \"open"), Reason::BadLine("description: \"open".into())),
        (file("name: a\ndescription: [b]"), Reason::BadLine("description: [b]".into())),
        ("---\nname: a\ndescription: b\n---\n \n\n".into(), Reason::EmptyBody),
        (
            file(&format!("name: a\ndescription: b\nx: {}", "y".repeat(MAX_FRONT_BYTES))),
            Reason::FrontMatterTooLarge,
        ),
        (
            format!("---\nname: a\ndescription: b\n---\n{}", "y".repeat(MAX_BODY_BYTES + 1)),
            Reason::BodyTooLarge,
        ),
    ];
    for (text, reason) in cases {
        let shown: String = text.chars().take(120).collect();
        assert_eq!(parse(&text, "f"), Err(reason), "{shown:?}");
    }
    // At the limits.
    let text = format!(
        "---\nname: {}\ndescription: {}\n---\n{}\n",
        "a".repeat(MAX_NAME_CHARS),
        "d".repeat(MAX_DESCRIPTION_CHARS),
        "y".repeat(MAX_BODY_BYTES)
    );
    assert_eq!(parse(&text, "f").unwrap().body.len(), MAX_BODY_BYTES);
}

/// No input, however broken, panics the parser.
#[test]
fn broken_text_is_refused_not_a_panic() {
    let pieces = [
        "---", "\n", "name", ":", " ", "\"", "'", "\\", "u", "[", "]", ",", "-", "|", ">", "#",
        "é", "description", "databases", "\t", "\r",
    ];
    let mut seed = 7u64;
    for _ in 0..20_000 {
        let mut text = String::from("---\n");
        for _ in 0..24 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            text.push_str(pieces[(seed >> 33) as usize % pieces.len()]);
        }
        text.push_str("\n---\nbody");
        let _ = parse(&text, "f");
    }
}

fn write(root: &Path, folder: &str, text: &str) -> PathBuf {
    let dir = root.join(folder);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(FILE_NAME);
    std::fs::write(&path, text).unwrap();
    path
}

fn named(name: &str) -> String {
    file(&format!("name: {name}\ndescription: The {name} skill."))
}

fn names(library: &Library) -> Vec<&str> {
    library.skills.iter().map(|skill| skill.name.as_str()).collect()
}

fn reasons(library: &Library) -> Vec<(&str, &Reason)> {
    library
        .problems
        .iter()
        .map(|problem| (problem.folder.as_str(), &problem.reason))
        .collect()
}

#[test]
fn a_folder_of_skills_is_read_in_the_order_of_its_folders() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "b-second", &named("twin"));
    write(root, "a-first", &named("twin"));
    write(root, "c", &named("other"));
    write(root, "d", "no front matter");
    std::fs::write(write(root, "e", ""), [0xff, 0xfe, 0x00]).unwrap();
    // Not skills: no SKILL.md, a plain file, a hidden folder, other files beside one.
    std::fs::create_dir_all(root.join("empty")).unwrap();
    std::fs::write(root.join("SKILL.md"), named("loose")).unwrap();
    write(root, ".hidden", &named("hidden"));
    std::fs::write(root.join("c/notes.md"), "ignored").unwrap();
    // A SKILL.md that is a folder.
    std::fs::create_dir_all(root.join("f/SKILL.md")).unwrap();
    let library = load(root);
    assert_eq!(names(&library), ["twin", "other"]);
    assert_eq!(library.skills[0].folder, "a-first");
    assert_eq!(
        reasons(&library),
        [
            ("b-second", &Reason::Duplicate("a-first".into())),
            ("d", &Reason::NoFrontMatter),
            ("e", &Reason::NotUtf8),
            ("f", &Reason::NotAFile),
        ]
    );
}

#[test]
fn a_folder_that_is_not_there_holds_nothing() {
    let temp = tempfile::tempdir().unwrap();
    assert_eq!(load(&temp.path().join("skills")), Library::default());
}

#[test]
fn only_sixty_four_are_used_and_a_huge_file_is_not_read_whole() {
    let temp = tempfile::tempdir().unwrap();
    for n in 0..MAX_SKILLS + 2 {
        write(temp.path(), &format!("s{n:03}"), &named(&format!("s{n:03}")));
    }
    let huge = format!("---\nname: huge\ndescription: d\n---\n{}", "y".repeat(1 << 20));
    write(temp.path(), "a-huge", &huge);
    let library = load(temp.path());
    assert_eq!(library.skills.len(), MAX_SKILLS);
    assert_eq!(
        reasons(&library),
        [
            ("a-huge", &Reason::BodyTooLarge),
            ("s064", &Reason::TooMany),
            ("s065", &Reason::TooMany),
        ]
    );
}

#[cfg(unix)]
#[test]
fn links_that_leave_the_skills_folder_are_refused() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    write(&outside, "secret", &named("secret"));
    let root = temp.path().join("skills");
    write(&root, "real", &named("real"));
    // A folder that links out, a file that links out, and one that stays inside.
    symlink(outside.join("secret"), root.join("a-folder")).unwrap();
    std::fs::create_dir_all(root.join("b-file")).unwrap();
    symlink(outside.join("secret/SKILL.md"), root.join("b-file/SKILL.md")).unwrap();
    std::fs::write(root.join("shared.md"), named("shared")).unwrap();
    std::fs::create_dir_all(root.join("c-inside")).unwrap();
    symlink("../shared.md", root.join("c-inside/SKILL.md")).unwrap();
    let library = load(&root);
    assert_eq!(names(&library), ["shared", "real"]);
    assert_eq!(
        reasons(&library),
        [("a-folder", &Reason::LeavesFolder), ("b-file", &Reason::LeavesFolder)]
    );
    // The skills folder itself may be a link (a user's dotfiles).
    let linked = temp.path().join("linked");
    symlink(&root, &linked).unwrap();
    assert_eq!(names(&load(&linked)), ["shared", "real"]);
}

#[test]
fn a_skill_fits_the_kinds_it_names_and_is_called_only_at_the_start() {
    let any = good("name: any\ndescription: b");
    let pg = good("name: pg\ndescription: b\ndatabases: [postgres]");
    assert!(any.fits(None) && any.fits(Some(ConnectionKind::Redis)));
    assert!(pg.fits(Some(ConnectionKind::PostgreSql)));
    assert!(!pg.fits(Some(ConnectionKind::MySql)) && !pg.fits(None));
    let skills = [any, pg];
    for (text, name) in [
        ("/pg", Some("pg")),
        ("/pg show me", Some("pg")),
        ("/pg\nshow me", Some("pg")),
        ("/pgx", None),
        ("/pg/data is full", None),
        ("/* pg */ select 1", None),
        (" /pg", None),
        ("use /pg", None),
        ("/", None),
    ] {
        assert_eq!(
            called(text, &skills).map(|skill| skill.name.as_str()),
            name,
            "{text:?}"
        );
    }
}

#[test]
fn the_list_is_cut_at_its_budget_and_says_how_many_are_left_out() {
    assert_eq!(context_text(&[]), None);
    let skills: Vec<Skill> = (0..10)
        .map(|n| good(&format!("name: s{n}\ndescription: {}", "d".repeat(1000))))
        .collect();
    let text = context_text(&skills).unwrap();
    assert!(text.starts_with(PARAGRAPH) && PARAGRAPH.starts_with(HEADING));
    assert!(text.contains("\n- s2: ddd") && !text.contains("\n- s3: "));
    assert!(text.ends_with("(7 more skills are left out of this list: it is full.)"));
    assert!(text.len() < PARAGRAPH.len() + LIST_BUDGET + 100);
}

/// A block scalar gives up no character, and a line indented less than the first is refused.
#[test]
fn a_block_scalar_keeps_every_character_of_its_lines() {
    let block = |lines: &str| parse(&file(&format!("name: a\ndescription: |\n{lines}")), "f");
    let skill = block("  \u{3000}收入规则\n  退款规则").unwrap();
    assert_eq!(skill.description, "收入规则 退款规则");
    assert_eq!(
        block("    First line\n  second line"),
        Err(Reason::BadLine("  second line".into()))
    );
    assert_eq!(block("\tTabbed"), Err(Reason::BadLine("\\tTabbed".into())));
    // Deeper lines keep what is beyond the first one's indentation.
    let skill = block("  one\n\n    two\n  three").unwrap();
    assert_eq!(skill.description, "one two three");
}

/// What cannot be seen does not reach the model in a text that counts as the user's request;
/// Markdown, tabs, code blocks and text of other languages stay as they are.
#[test]
fn a_body_loses_its_invisible_characters_and_nothing_else() {
    let kept = "# Rules\n\n```sql\n\tSELECT  1;\n```\n- Doanh thu tính theo đơn đã trả, e\u{0301}\n- 退款规则\u{3000}全角空格 😀";
    let hidden = "\u{202E}\u{2066}\u{200B}\u{FEFF}\u{E0041}\u{E007F}\u{0007}";
    let skill = parse(
        &format!("---\nname: a\ndescription: d{hidden}e\n---\n{kept}{hidden}\n"),
        "f",
    )
    .unwrap();
    assert_eq!(&*skill.body, kept);
    assert_eq!(skill.description, "de");
    assert_eq!(
        parse(&format!("---\nname: a\ndescription: d\n---\n{hidden}\n"), "f"),
        Err(Reason::EmptyBody)
    );
}

/// A joiner spells a Persian word and joins an emoji; anywhere else, or more than one of them, it only hides something.
#[test]
fn a_joiner_stays_where_a_word_or_an_emoji_needs_it() {
    let kept = "می\u{200C}خواهم 👨\u{200D}👩 ❤\u{FE0F}\u{200D}🔥";
    assert_eq!(visible(kept), kept);
    assert_eq!(visible("a\u{200D}b \u{200C}é 👨\u{200D}\u{200C}\u{200D}👩\u{200D}"), "ab é 👨\u{200D}👩");
    assert_eq!(visible("葛\u{E0100}é\u{E01EF}\u{E0041}x"), "葛éx");
}

/// What is opened is what is checked: whatever took the file's place after it was looked at is
/// refused, and a pipe nobody writes to does not hold the read.
#[cfg(unix)]
#[test]
fn a_file_swapped_after_it_was_looked_at_is_refused() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    write(&outside, "a", &named("secret"));
    write(&temp.path().join("skills"), "a", &named("a"));
    let root = std::fs::canonicalize(temp.path().join("skills")).unwrap();
    let path = root.join("a").join(FILE_NAME);
    let real = std::fs::canonicalize(&path).unwrap();
    assert!(open_inside(&root, &path, &real).is_ok());

    std::fs::remove_file(&path).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&path).status().unwrap();
    assert!(made.success());
    assert_eq!(open_inside(&root, &path, &real).unwrap_err(), Reason::NotAFile);

    std::fs::remove_file(&path).unwrap();
    symlink(outside.join("a").join(FILE_NAME), &path).unwrap();
    assert!(open_inside(&root, &path, &real).is_err(), "a link in the file's place");

    // The folder swapped for a link out: the open goes through it, the second look does not.
    std::fs::remove_dir_all(root.join("a")).unwrap();
    symlink(outside.join("a"), root.join("a")).unwrap();
    assert_eq!(
        open_inside(&root, &path, &real).unwrap_err(),
        Reason::LeavesFolder
    );
}
