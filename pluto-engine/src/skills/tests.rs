use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::file::SkillFileError;
use super::load::LoadedSkills;
use super::*;
use crate::access::{PromptSourcePaths, normalize_protected_roots};

struct Fixture {
    _directory: tempfile::TempDir,
    base: PathBuf,
    roots: SkillRoots,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(directory.path()).unwrap();
        for name in ["workspace", "home/.pluto"] {
            std::fs::create_dir_all(base.join(name)).unwrap();
        }
        let roots = SkillRoots {
            workspace: base.join("workspace"),
            extra_roots: Vec::new(),
            protected: vec![base.join("home/.pluto")],
            sources: PromptSourcePaths {
                pluto_home: Some(base.join("home/.pluto")),
                home_dir: Some(base.join("home")),
            },
        };
        Self {
            _directory: directory,
            base,
            roots,
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.base.join(relative)
    }

    fn write(&self, relative: &str, contents: impl AsRef<[u8]>) {
        let path = self.path(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn skill(&self, directory: &str, frontmatter: &str) {
        self.write(
            &format!("{directory}/SKILL.md"),
            format!("---\n{frontmatter}\n---\nbody\n"),
        );
    }

    fn valid(&self, directory: &str) {
        self.skill(directory, "description: does a thing");
    }

    fn link(&self, target: impl AsRef<Path>, at: &str) {
        let at = self.path(at);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, at).unwrap();
    }

    fn load(&self) -> LoadedSkills {
        load(&self.roots)
    }
}

fn names(loaded: &LoadedSkills) -> Vec<&str> {
    loaded
        .catalog
        .entries()
        .map(|entry| entry.name().as_str())
        .collect()
}

fn kinds(loaded: &LoadedSkills) -> Vec<(PathBuf, SkillFailureKind)> {
    loaded
        .failures
        .iter()
        .map(|failure| (failure.path.clone(), failure.kind.clone()))
        .collect()
}

#[test]
fn each_source_outranks_every_later_one() {
    let mut fixture = Fixture::new();
    fixture.roots.extra_roots = vec![
        fixture.path("extra-b"),
        fixture.path("workspace"),
        fixture.path("extra-a"),
    ];
    let ranked = [
        ("workspace/.pluto", SkillSource::Workspace),
        ("workspace/.agents", SkillSource::Workspace),
        ("workspace/.claude", SkillSource::Workspace),
        ("extra-a/.pluto", SkillSource::ExtraRoot),
        ("extra-b/.pluto", SkillSource::ExtraRoot),
        ("extra-a/.agents", SkillSource::ExtraRoot),
        ("extra-b/.agents", SkillSource::ExtraRoot),
        ("extra-a/.claude", SkillSource::ExtraRoot),
        ("extra-b/.claude", SkillSource::ExtraRoot),
        ("home/.pluto", SkillSource::PlutoHome),
        ("home/.agents", SkillSource::Home),
        ("home/.claude", SkillSource::Home),
    ];
    for (directory, _) in ranked {
        fixture.valid(&format!("{directory}/skills/shared"));
    }

    for (rank, (directory, source)) in ranked.iter().enumerate() {
        let loaded = fixture.load();

        let winner = loaded.catalog.get("shared").unwrap();
        let root = fixture.path(&format!("{directory}/skills/shared"));
        assert_eq!((winner.root(), winner.source()), (root.as_path(), *source));
        let shadowed: Vec<_> = ranked[rank + 1..]
            .iter()
            .map(|(directory, _)| {
                (
                    fixture.path(&format!("{directory}/skills/shared/SKILL.md")),
                    SkillFailureKind::Shadowed {
                        name: "shared".parse().unwrap(),
                        winner: root.join("SKILL.md"),
                    },
                )
            })
            .collect();
        assert_eq!(kinds(&loaded), shadowed);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn a_shadow_notice_names_the_skill_and_both_paths() {
    let fixture = Fixture::new();
    fixture.skill("workspace/.claude/skills/one", "name: same\ndescription: d");
    fixture.skill("home/.claude/skills/two", "name: same\ndescription: d");

    let loaded = fixture.load();

    assert_eq!(loaded.failures.len(), 1);
    assert_eq!(
        loaded.failures[0].to_string(),
        format!(
            "{}: the name 'same' is already taken by {}",
            fixture.path("home/.claude/skills/two/SKILL.md").display(),
            fixture
                .path("workspace/.claude/skills/one/SKILL.md")
                .display()
        )
    );
}

#[test]
fn a_skill_reached_twice_is_not_a_duplicate() {
    let mut fixture = Fixture::new();
    fixture.roots.sources.home_dir = Some(fixture.path("workspace"));
    fixture.valid("workspace/.agents/skills/real");
    fixture.link("../.agents/skills", "workspace/.claude/skills");
    fixture.link("real", "workspace/.agents/skills/same");
    fixture.skill("workspace/.pluto/skills/broken", "description: [a]");
    fixture.link("absent", "workspace/.agents/skills/dangling");

    let loaded = fixture.load();

    assert_eq!(names(&loaded), ["real"]);
    assert_eq!(loaded.failures.len(), 2, "{:?}", loaded.failures);
}

#[test]
fn accepted_frontmatter_variations_load() {
    let fixture = Fixture::new();
    let skills = "workspace/.claude/skills";
    fixture.write(
        &format!("{skills}/crlf/SKILL.md"),
        "\u{feff}---\r\ndescription: windows\r\n---\r\n\r\nfirst\r\nsecond\r\n",
    );
    fixture.skill(
        &format!("{skills}/extra-keys"),
        "description: '  padded  '\ncompatibility: any\nversion: 2\nhooks:\n  Stop: [a]\n\
         license: [mit]\nmetadata:\n  nested: {deep: [1, true, null]}\nallowed-tools: Read, Bash",
    );
    fixture.skill(
        &format!("{skills}/listed-tools"),
        "description: d\nallowed-tools: [Read, Bash]\ndisable-model-invocation: false\nname:",
    );
    fixture.skill(
        &format!("{skills}/folder"),
        "name: declared\ndescription: d",
    );

    let loaded = fixture.load();

    assert_eq!(kinds(&loaded), []);
    assert_eq!(
        names(&loaded),
        ["crlf", "declared", "extra-keys", "listed-tools"]
    );
    let crlf = loaded.catalog.get("crlf").unwrap();
    assert_eq!(
        (crlf.description(), crlf.body()),
        ("windows", "first\r\nsecond")
    );
    assert_eq!(
        loaded.catalog.get("extra-keys").unwrap().description(),
        "padded"
    );
}

#[test]
fn every_broken_skill_is_reported_and_its_sibling_still_loads() {
    let fixture = Fixture::new();
    let skills = "workspace/.claude/skills";
    fixture.valid(&format!("{skills}/sibling"));
    let header = |frontmatter: &str| format!("---\n{frontmatter}\n---\nbody\n").into_bytes();
    let wrong = |key| SkillFailureKind::WrongType { key };
    let long = format!("{}x", "é".repeat(MAX_DESCRIPTION_BYTES / 2));
    let cases: Vec<(&str, Vec<u8>, SkillFailureKind)> = vec![
        ("bare", b"body".to_vec(), SkillFailureKind::NoFrontmatter),
        ("blank", Vec::new(), SkillFailureKind::NoFrontmatter),
        (
            "open",
            b"---\ndescription: d\nbody".to_vec(),
            SkillFailureKind::UnterminatedFrontmatter,
        ),
        ("none", header(""), SkillFailureKind::MissingDescription),
        (
            "undescribed",
            header("name: undescribed"),
            SkillFailureKind::MissingDescription,
        ),
        (
            "spaces",
            header("description: '   '"),
            SkillFailureKind::MissingDescription,
        ),
        (
            "long",
            header(&format!("description: {long}")),
            SkillFailureKind::DescriptionTooLong {
                limit: MAX_DESCRIPTION_BYTES,
            },
        ),
        ("list", header("description: [a]"), wrong("description")),
        ("number", header("description: 5"), wrong("description")),
        (
            "flag-name",
            header("name: true\ndescription: d"),
            wrong("name"),
        ),
        (
            "map-tools",
            header("description: d\nallowed-tools: {a: b}"),
            wrong("allowed-tools"),
        ),
        (
            "number-tool",
            header("description: d\nallowed-tools: [Read, 1, Bash]"),
            wrong("allowed-tools"),
        ),
        (
            "nested-tool",
            header("description: d\nallowed-tools: [[Read]]"),
            wrong("allowed-tools"),
        ),
        (
            "word-flag",
            header("description: d\ndisable-model-invocation: yes please"),
            wrong("disable-model-invocation"),
        ),
        (
            "declared",
            header("name: Not_Valid\ndescription: d"),
            InvalidSkillName.into(),
        ),
        ("Bad Dir", header("description: d"), InvalidSkillName.into()),
        (
            "empty",
            b"---\ndescription: d\n---\n \n\n".to_vec(),
            SkillFailureKind::EmptyBody,
        ),
        (
            "binary",
            b"---\ndescription: d\n---\n\xff".to_vec(),
            SkillFailureKind::NotUtf8,
        ),
        (
            "syntax",
            header("description: d\nbad: [unclosed"),
            SkillFailureKind::InvalidYaml { line: Some(4) },
        ),
        (
            "twice",
            header("description: a\ndescription: b"),
            SkillFailureKind::InvalidYaml { line: None },
        ),
        (
            "sequence",
            header("- a\n- b"),
            SkillFailureKind::InvalidYaml { line: Some(2) },
        ),
    ];
    for (name, contents, _) in &cases {
        fixture.write(&format!("{skills}/{name}/SKILL.md"), contents);
    }

    let loaded = fixture.load();

    assert_eq!(names(&loaded), ["sibling"]);
    assert_eq!(loaded.failures.len(), cases.len(), "{:?}", loaded.failures);
    for (name, _, expected) in cases {
        let path = fixture.path(&format!("{skills}/{name}/SKILL.md"));
        let found = loaded
            .failures
            .iter()
            .find(|failure| failure.path == path)
            .unwrap_or_else(|| panic!("no failure for {name}"));
        match (&found.kind, &expected) {
            // Which line the parser blames for a repeated key is its business.
            (
                SkillFailureKind::InvalidYaml { .. },
                SkillFailureKind::InvalidYaml { line: None },
            ) => {}
            _ => assert_eq!(found.kind, expected, "{name}"),
        }
    }
}

#[test]
fn what_is_not_a_regular_readable_file_is_refused() {
    let fixture = Fixture::new();
    let skills = "workspace/.claude/skills";
    fixture.valid(&format!("{skills}/sibling"));
    std::fs::create_dir_all(fixture.path(&format!("{skills}/folder/SKILL.md"))).unwrap();
    std::fs::create_dir_all(fixture.path(&format!("{skills}/pipe"))).unwrap();
    let pipe = fixture.path(&format!("{skills}/pipe/SKILL.md"));
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    fixture.link("absent", &format!("{skills}/dangling/SKILL.md"));
    fixture.link("absent", &format!("{skills}/broken-link"));
    fixture.write("workspace/.agents/skills", "a file");
    fixture.write(&format!("{skills}/README.md"), "not a skill");
    fixture.write(&format!("{skills}/resources/notes.md"), "not a skill");
    fixture.link("../../../outside.txt", &format!("{skills}/linked-file"));
    fixture.write("outside.txt", "x");

    let loaded = fixture.load();

    let missing = SkillFailureKind::Unreadable(std::io::ErrorKind::NotFound);
    let at = |name: &str| fixture.path(&format!("{skills}/{name}"));
    assert_eq!(names(&loaded), ["sibling"]);
    assert_eq!(
        kinds(&loaded),
        [
            (
                fixture.path("workspace/.agents/skills"),
                SkillFailureKind::NotADirectory
            ),
            (at("broken-link"), missing.clone()),
            (at("dangling/SKILL.md"), missing),
            (at("folder/SKILL.md"), SkillFailureKind::NotRegularFile),
            (at("pipe/SKILL.md"), SkillFailureKind::NotRegularFile),
        ]
    );
}

#[test]
fn a_skill_the_model_may_not_start_is_silent_and_keeps_its_name() {
    let fixture = Fixture::new();
    fixture.skill(
        "workspace/.claude/skills/manual",
        "description: d\ndisable-model-invocation: true",
    );
    fixture.skill(
        "workspace/.claude/skills/sloppy",
        "disable-model-invocation: true",
    );
    fixture.skill(
        "workspace/.claude/skills/Not Named",
        "disable-model-invocation: true",
    );

    let silent = fixture.load();
    assert_eq!(names(&silent), Vec::<&str>::new());
    assert_eq!(kinds(&silent), []);

    fixture.valid("home/.claude/skills/manual");
    fixture.valid("home/.claude/skills/sloppy");
    let loaded = fixture.load();

    assert_eq!(names(&loaded), Vec::<&str>::new());
    assert_eq!(loaded.failures.len(), 2);
    assert!(
        loaded
            .failures
            .iter()
            .all(|failure| matches!(failure.kind, SkillFailureKind::Shadowed { .. }))
    );
}

#[test]
fn a_skill_that_resolves_outside_its_directory_is_refused() {
    let fixture = Fixture::new();
    let skills = "workspace/.claude/skills";
    fixture.valid(&format!("{skills}/sibling"));
    fixture.valid("workspace/elsewhere/away");
    fixture.link(
        fixture.path("workspace/elsewhere/away"),
        &format!("{skills}/away"),
    );
    fixture.link(
        "../sibling/SKILL.md",
        &format!("{skills}/borrowed/SKILL.md"),
    );
    fixture.link(
        fixture.path("workspace/elsewhere/away/SKILL.md"),
        &format!("{skills}/escaped/SKILL.md"),
    );
    fixture.valid(&format!("{skills}/group/nested"));
    fixture.link("group/nested", &format!("{skills}/nested"));

    let loaded = fixture.load();

    let at = |name: &str| fixture.path(&format!("{skills}/{name}"));
    assert_eq!(names(&loaded), ["nested", "sibling"]);
    assert_eq!(
        kinds(&loaded),
        [
            (at("away"), SkillFailureKind::OutsideRoot),
            (at("borrowed/SKILL.md"), SkillFailureKind::OutsideRoot),
            (at("escaped/SKILL.md"), SkillFailureKind::OutsideRoot),
        ]
    );
}

#[test]
fn a_skill_may_link_to_one_in_another_searched_directory() {
    let fixture = Fixture::new();
    fixture.valid("workspace/.agents/skills/shared");
    fixture.valid("workspace/.agents/skills/group/deep");
    fixture.valid("home/.claude/skills/personal");
    let claude = "workspace/.claude/skills";
    fixture.link("../../.agents/skills/shared", &format!("{claude}/shared"));
    fixture.link("../../.agents/skills/group/deep", &format!("{claude}/deep"));
    fixture.link(
        fixture.path("home/.claude/skills/personal"),
        &format!("{claude}/personal"),
    );

    let loaded = fixture.load();

    assert_eq!(names(&loaded), ["personal", "shared"]);
    assert_eq!(
        kinds(&loaded),
        [(
            fixture.path(&format!("{claude}/deep")),
            SkillFailureKind::OutsideRoot
        )]
    );
}

#[test]
fn a_project_skills_directory_must_stay_in_its_project_and_a_home_one_need_not() {
    let mut fixture = Fixture::new();
    std::fs::create_dir_all(fixture.path("extra")).unwrap();
    fixture.roots.extra_roots.push(fixture.path("extra"));
    fixture.valid("elsewhere/one/first");
    fixture.valid("elsewhere/two/second");
    fixture.valid("elsewhere/three/third");
    fixture.valid("workspace/tools/fourth");
    fixture.link(fixture.path("elsewhere/one"), "workspace/.pluto/skills");
    fixture.link("../tools", "workspace/.agents/skills");
    fixture.link(fixture.path("elsewhere/two"), "extra/.claude/skills");
    fixture.link(fixture.path("elsewhere/three"), "home/.claude/skills");
    // A refused directory does not become a place to link to.
    fixture.link(
        fixture.path("elsewhere/one/first"),
        "workspace/.claude/skills/first",
    );

    let loaded = fixture.load();

    assert_eq!(names(&loaded), ["fourth", "third"]);
    assert_eq!(
        kinds(&loaded),
        [
            "workspace/.pluto/skills",
            "workspace/.claude/skills/first",
            "extra/.claude/skills",
        ]
        .map(|path| (fixture.path(path), SkillFailureKind::OutsideRoot))
    );
}

#[test]
fn only_the_pluto_home_source_reads_inside_a_protected_root() {
    let mut fixture = Fixture::new();
    fixture.roots.protected.push(fixture.path("secret"));
    fixture.valid("home/.pluto/skills/own");
    fixture.valid("secret/skills/hidden");
    fixture.link(fixture.path("secret/skills"), "workspace/.agents/skills");
    fixture.link(
        fixture.path("home/.pluto/skills"),
        "workspace/.claude/skills",
    );
    fixture.valid("home/.pluto/private");
    fixture.link("../private", "home/.pluto/skills/private");

    let loaded = fixture.load();

    assert_eq!(names(&loaded), ["own"]);
    let own = loaded.catalog.get("own").unwrap();
    assert_eq!(own.source(), SkillSource::PlutoHome);
    assert_eq!(
        kinds(&loaded),
        [
            (
                fixture.path("workspace/.agents/skills"),
                SkillFailureKind::Protected
            ),
            (
                fixture.path("workspace/.claude/skills"),
                SkillFailureKind::Protected
            ),
            (
                fixture.path("home/.pluto/skills/private"),
                SkillFailureKind::OutsideRoot
            ),
        ]
    );
}

#[test]
fn a_pluto_home_skills_link_into_another_protected_root_is_refused() {
    let mut fixture = Fixture::new();
    fixture.roots.protected.push(fixture.path("home/.visor"));
    fixture.valid("home/.visor/skills/hidden");
    fixture.link("../.visor/skills", "home/.pluto/skills");

    let loaded = fixture.load();

    assert_eq!(names(&loaded), Vec::<&str>::new());
    assert_eq!(
        kinds(&loaded),
        [(
            fixture.path("home/.pluto/skills"),
            SkillFailureKind::Protected
        )]
    );
}

#[test]
fn a_protected_directory_inside_a_skill_source_is_neither_loaded_nor_listed() {
    let mut fixture = Fixture::new();
    let skills = "workspace/.claude/skills";
    fixture.roots.protected = vec![
        fixture.path(&format!("{skills}/locked")),
        fixture.path(&format!("{skills}/open/state")),
        fixture.path(&format!("{skills}/inner/state")),
    ];
    fixture.valid(&format!("{skills}/locked"));
    fixture.valid(&format!("{skills}/open"));
    fixture.write(&format!("{skills}/open/state/token"), "x");
    fixture.write(&format!("{skills}/open/notes"), "x");
    fixture.write(
        &format!("{skills}/inner/state/real"),
        "---\ndescription: d\n---\nbody",
    );
    fixture.link("state/real", &format!("{skills}/inner/SKILL.md"));

    let loaded = fixture.load();

    assert_eq!(names(&loaded), ["open"]);
    assert_eq!(loaded.catalog.get("open").unwrap().manifest(), "notes");
    assert_eq!(
        kinds(&loaded),
        [
            (
                fixture.path(&format!("{skills}/inner/SKILL.md")),
                SkillFailureKind::Protected
            ),
            (
                fixture.path(&format!("{skills}/locked")),
                SkillFailureKind::Protected
            ),
        ]
    );
}

/// macOS volumes are case-insensitive by default, so another spelling of a path
/// reaches the same directory.
#[cfg(target_os = "macos")]
#[test]
fn another_spelling_of_a_path_neither_escapes_nor_breaks_containment() {
    let mut fixture = Fixture::new();
    std::fs::create_dir_all(fixture.path("secret/skills")).unwrap();
    fixture.roots.protected = normalize_protected_roots(&[fixture.path("SECRET")]);
    fixture.valid("secret/skills/hidden");
    fixture.link(fixture.path("Secret/SKILLS"), "workspace/.agents/skills");
    fixture.valid("workspace/.claude/skills/real");
    fixture.link("../SKILLS/Real", "workspace/.claude/skills/alias");

    let loaded = fixture.load();

    assert_eq!(names(&loaded), ["alias"]);
    assert_eq!(
        kinds(&loaded),
        [(
            fixture.path("workspace/.agents/skills"),
            SkillFailureKind::Protected
        )]
    );
}

#[test]
fn the_file_frontmatter_and_description_limits_are_inclusive() {
    let fixture = Fixture::new();
    let skills = "workspace/.claude/skills";
    let file = |name: &str, bytes: usize| {
        let head = "---\ndescription: d\n---\n";
        let contents = format!("{head}{}", "x".repeat(bytes - head.len()));
        fixture.write(&format!("{skills}/{name}/SKILL.md"), contents);
    };
    let frontmatter = |name: &str, bytes: usize| {
        let head = "description: d\n#";
        let yaml = format!("{head}{}\n", "x".repeat(bytes - head.len() - 1));
        assert_eq!(yaml.len(), bytes);
        fixture.write(
            &format!("{skills}/{name}/SKILL.md"),
            format!("---\n{yaml}---\nbody"),
        );
    };
    file("file-at", MAX_SKILL_FILE_BYTES);
    file("file-past", MAX_SKILL_FILE_BYTES + 1);
    frontmatter("head-at", MAX_FRONTMATTER_BYTES);
    frontmatter("head-past", MAX_FRONTMATTER_BYTES + 1);
    fixture.skill(
        &format!("{skills}/words-at"),
        &format!("description: {}", "é".repeat(MAX_DESCRIPTION_BYTES / 2)),
    );

    let loaded = fixture.load();

    let at = |name: &str| fixture.path(&format!("{skills}/{name}/SKILL.md"));
    assert_eq!(names(&loaded), ["file-at", "head-at", "words-at"]);
    assert_eq!(
        kinds(&loaded),
        [
            (
                at("file-past"),
                SkillFailureKind::TooLarge {
                    limit: MAX_SKILL_FILE_BYTES
                }
            ),
            (
                at("head-past"),
                SkillFailureKind::FrontmatterTooLarge {
                    limit: MAX_FRONTMATTER_BYTES
                }
            ),
        ]
    );
}

#[test]
fn a_source_is_searched_up_to_its_entry_limit() {
    let fixture = Fixture::new();
    let skills = "workspace/.claude/skills";
    fixture.valid(&format!("{skills}/real"));
    for index in 1..MAX_SOURCE_ENTRIES {
        fixture.write(&format!("{skills}/file-{index}"), "");
    }
    let at_limit = fixture.load();
    assert_eq!(names(&at_limit), ["real"]);
    assert_eq!(kinds(&at_limit), []);

    fixture.write(&format!("{skills}/one-more"), "");
    let past = fixture.load();

    assert_eq!(
        kinds(&past),
        [(
            fixture.path(skills),
            SkillFailureKind::TooManyEntries {
                limit: MAX_SOURCE_ENTRIES
            }
        )]
    );
}

#[test]
fn the_catalog_stops_at_its_skill_limit() {
    let fixture = Fixture::new();
    for index in 0..MAX_SKILLS {
        fixture.valid(&format!("workspace/.claude/skills/s{index:03}"));
    }
    // Neither takes a place in a full catalog.
    fixture.valid("home/.agents/skills/s000");
    fixture.skill(
        "home/.agents/skills/manual",
        "disable-model-invocation: true",
    );
    let full = fixture.load();
    assert_eq!(full.catalog.entries().count(), MAX_SKILLS);
    assert_eq!(full.failures.len(), 1, "{:?}", full.failures);

    fixture.valid("home/.agents/skills/over");
    fixture.valid("home/.agents/skills/past");
    fixture.valid("home/.claude/skills/later");
    let past = fixture.load();

    assert_eq!(past.catalog.entries().count(), MAX_SKILLS);
    assert_eq!(
        kinds(&past),
        [(
            fixture.path("home/.agents/skills/over/SKILL.md"),
            SkillFailureKind::TooManySkills { limit: MAX_SKILLS }
        )]
    );
}

#[test]
fn skill_text_stops_at_its_total_limit_without_handing_a_name_down() {
    let fixture = Fixture::new();
    let body = |directory: &str, bytes: usize| {
        fixture.write(
            &format!("{directory}/SKILL.md"),
            format!("---\ndescription: d\n---\n{}", "x".repeat(bytes)),
        );
    };
    let each = MAX_SKILL_FILE_BYTES / 2;
    let count = MAX_TOTAL_BODY_BYTES / each;
    for index in 0..count - 1 {
        body(&format!("workspace/.pluto/skills/a{index:02}"), each);
    }
    body("workspace/.agents/skills/big", each + 1);
    body("workspace/.claude/skills/fits", each);
    body("home/.claude/skills/big", 1);
    body("home/.claude/skills/late", 1);

    let loaded = fixture.load();

    assert_eq!(loaded.catalog.entries().count(), count);
    assert!(loaded.catalog.get("fits").is_some());
    assert!(loaded.catalog.get("big").is_none());
    let total: usize = loaded
        .catalog
        .entries()
        .map(|entry| entry.body().len())
        .sum();
    assert_eq!(total, MAX_TOTAL_BODY_BYTES);
    let limit = MAX_TOTAL_BODY_BYTES;
    let big = fixture.path("workspace/.agents/skills/big/SKILL.md");
    assert_eq!(
        kinds(&loaded),
        [
            (big.clone(), SkillFailureKind::BodyBudget { limit }),
            (
                fixture.path("home/.claude/skills/big/SKILL.md"),
                SkillFailureKind::Shadowed {
                    name: "big".parse().unwrap(),
                    winner: big
                }
            ),
            (
                fixture.path("home/.claude/skills/late/SKILL.md"),
                SkillFailureKind::BodyBudget { limit }
            ),
        ]
    );
}

#[test]
fn the_manifest_lists_bundled_files_in_path_order_without_following_links() {
    let fixture = Fixture::new();
    let skill = "workspace/.claude/skills/kit";
    fixture.valid(skill);
    for file in [
        "z.txt",
        "b/two",
        "b/one",
        "a.md",
        "sub/SKILL.md",
        ".git/config",
        "nested/.git",
        "line\nbreak",
    ] {
        fixture.write(&format!("{skill}/{file}"), "x");
    }
    fixture.write("outside/secret", "x");
    fixture.link(fixture.path("outside"), &format!("{skill}/dir-link"));
    fixture.link("a.md", &format!("{skill}/file-link"));

    let loaded = fixture.load();

    assert_eq!(
        loaded.catalog.get("kit").unwrap().manifest(),
        "a.md\nb/one\nb/two\nsub/SKILL.md\nz.txt\n... 1 more files omitted"
    );
}

#[test]
fn the_manifest_is_cut_by_file_count_size_and_walk_length() {
    let fixture = Fixture::new();
    let fill = |skill: &str, count: usize, width: usize| {
        let directory = format!("workspace/.claude/skills/{skill}");
        fixture.valid(&directory);
        for index in 0..count {
            fixture.write(&format!("{directory}/{index:0width$}"), "");
        }
    };
    fill("files-at", MAX_MANIFEST_FILES, 4);
    fill("files-past", MAX_MANIFEST_FILES + 1, 4);
    fill("wide", MAX_MANIFEST_FILES, 200);
    // `SKILL.md` is the other entry the walk visits.
    fill("walk-at", MAX_MANIFEST_WALK_ENTRIES - 1, 4);
    fill("walk-past", MAX_MANIFEST_WALK_ENTRIES, 4);

    let loaded = fixture.load();
    let manifest = |name: &str| loaded.catalog.get(name).unwrap().manifest();

    assert_eq!(manifest("files-at").lines().count(), MAX_MANIFEST_FILES);
    assert!(!manifest("files-at").contains("..."));
    assert_eq!(
        manifest("files-past").lines().count(),
        MAX_MANIFEST_FILES + 1
    );
    assert!(manifest("files-past").ends_with("\n... 1 more files omitted"));

    let wide = manifest("wide");
    assert!(wide.len() <= MAX_MANIFEST_BYTES, "{}", wide.len());
    assert!(wide.len() > MAX_MANIFEST_BYTES - 400, "{}", wide.len());
    let listed = wide.lines().count() - 1;
    assert!(wide.ends_with(&format!(
        "\n... {} more files omitted",
        MAX_MANIFEST_FILES - listed
    )));

    let stopped = "... the search stopped after 2000 entries";
    assert!(!manifest("walk-at").contains(stopped));
    assert!(manifest("walk-past").ends_with(stopped));
}

#[test]
fn hostile_yaml_is_dealt_with_quickly() {
    let fixture = Fixture::new();
    let skills = "workspace/.claude/skills";
    let mut laughs = String::from("a0: &a0 [x,x,x,x,x,x,x,x,x]\n");
    for level in 1..12 {
        let previous = format!("*a{}", level - 1);
        laughs.push_str(&format!(
            "a{level}: &a{level} [{}]\n",
            vec![previous; 9].join(",")
        ));
    }
    let room = MAX_FRONTMATTER_BYTES - 200;
    let long_scalar = "1".repeat(room / 2);
    let repeated = vec!["*s"; room / 2 / 3].join(",");
    let cases = [
        ("laughs-ignored", format!("{laughs}description: d")),
        ("laughs-known", format!("{laughs}description: *a11")),
        (
            "laughs-tools",
            format!("{laughs}description: d\nallowed-tools: *a11"),
        ),
        (
            "wide-aliases",
            format!("m: &s {long_scalar}\ndescription: d\nallowed-tools: [{repeated}]"),
        ),
        ("flow", format!("description: d\nm: {}", "[".repeat(room))),
        (
            "closed-flow",
            format!(
                "description: d\nm: {}{}",
                "[".repeat(room / 2),
                "]".repeat(room / 2)
            ),
        ),
        (
            "deep-known",
            format!(
                "description: d\nallowed-tools: {}{}",
                "[".repeat(room / 2),
                "]".repeat(room / 2)
            ),
        ),
        (
            "block",
            format!("description: d\nm:\n {}x", "- ".repeat(room / 2)),
        ),
        (
            "keys",
            format!("description: d\nm: {{{}}}", "? [".repeat(room / 3)),
        ),
    ];
    for (name, frontmatter) in &cases {
        for copy in 0..4 {
            fixture.skill(&format!("{skills}/{name}-{copy}"), frontmatter);
        }
    }

    let started = Instant::now();
    let loaded = fixture.load();
    let elapsed = started.elapsed();

    assert!(elapsed < Duration::from_secs(120), "{elapsed:?}");
    assert_eq!(
        loaded.catalog.entries().count() + loaded.failures.len(),
        cases.len() * 4
    );
    assert!(loaded.catalog.get("laughs-ignored-0").is_some());
    assert!(loaded.catalog.get("laughs-known-0").is_none());
}

#[test]
fn a_failure_never_quotes_the_file() {
    let fixture = Fixture::new();
    let skills = "workspace/.claude/skills";
    for (name, frontmatter) in [
        ("type", "description: d\nallowed-tools: {SENTINEL: 1}"),
        ("name", "name: SENTINEL\ndescription: d"),
        ("alias", "description: *SENTINEL"),
        ("tag", "description: !SENTINEL x"),
        ("twice", "description: SENTINEL\ndescription: SENTINEL"),
        ("syntax", "description: [SENTINEL"),
        ("top", "SENTINEL"),
        (
            "number",
            "description: d\ndisable-model-invocation: SENTINEL",
        ),
    ] {
        fixture.skill(&format!("{skills}/{name}"), frontmatter);
    }

    let loaded = fixture.load();

    assert_eq!(loaded.failures.len(), 8, "{:?}", loaded.failures);
    for failure in &loaded.failures {
        assert!(
            !format!("{failure} {failure:?}").contains("SENTINEL"),
            "{failure:?}"
        );
    }
}

#[test]
fn names_follow_the_length_and_hyphen_rules() {
    for name in ["a", "9", "a-b-9", &"x".repeat(MAX_NAME_BYTES)] {
        assert!(name.parse::<SkillName>().is_ok(), "{name}");
    }
    for name in [
        "",
        "-a",
        "a-",
        "a--b",
        "A",
        "a_b",
        "a.b",
        "a b",
        "é",
        "../a",
        &"x".repeat(MAX_NAME_BYTES + 1),
    ] {
        assert!(name.parse::<SkillName>().is_err(), "{name}");
    }
}

/// The listed block when the skills `s000`.. have descriptions of `lengths`.
fn catalog_of(lengths: &[usize]) -> String {
    let fixture = Fixture::new();
    for (index, length) in lengths.iter().enumerate() {
        fixture.skill(
            &format!("workspace/.claude/skills/s{index:03}"),
            &format!("description: {}", "d".repeat(*length)),
        );
    }
    super::catalog_block(&fixture.load().catalog, true).unwrap()
}

#[test]
fn the_list_stops_at_its_limit_and_counts_what_it_left_out() {
    // The footer's reserve is kept even when nothing is left out.
    let full = super::prompt::MAX_CATALOG_BYTES - 128;
    let probe = catalog_of(&[1]);
    let line = "<skill name=\"s000\" source=\"workspace\">d</skill>\n";
    let overhead = line.len() - 1;
    let fixed = probe.len() - line.len();
    let room = full - fixed;
    let mut lengths = vec![1024; room / (overhead + 1024)];
    let rest = room % (overhead + 1024);
    if rest > overhead {
        lengths.push(rest - overhead);
    } else {
        lengths[0] -= overhead + 1 - rest;
        lengths.push(1);
    }
    let last = format!("name=\"s{:03}\"", lengths.len() - 1);

    let block = catalog_of(&lengths);
    assert_eq!(block.len(), full);
    assert!(block.contains(&last) && !block.contains("Omitted"));

    *lengths.last_mut().unwrap() += 1;
    let block = catalog_of(&lengths);
    assert!(!block.contains(&last));
    assert!(
        block.ends_with(
            "</skill>\nOmitted 1 additional skills due to catalog size limit.\n</available_skills>"
        ),
        "{block}"
    );

    lengths.extend([1, 1, 1]);
    let block = catalog_of(&lengths);
    assert!(block.contains("\nOmitted 4 additional skills"));
    assert!(block.len() <= super::prompt::MAX_CATALOG_BYTES);
}

#[test]
fn each_body_knows_the_line_it_starts_on() {
    let fixture = Fixture::new();
    for (name, text) in [
        ("plain", "---\ndescription: d\n---\nfirst\n"),
        ("padded", "---\ndescription: d\n---\n\n  \n  first\n"),
        ("crlf", "---\r\ndescription: d\r\n---\r\n\r\nfirst\r\n"),
        ("marked", "\u{feff}---\ndescription: d\nx: y\n---\nfirst"),
    ] {
        fixture.write(&format!("workspace/.claude/skills/{name}/SKILL.md"), text);
    }

    let loaded = fixture.load();

    let lines: Vec<_> = loaded
        .catalog
        .entries()
        .map(|entry| (entry.name().as_str(), entry.body_line()))
        .collect();
    assert_eq!(
        lines,
        [("crlf", 5), ("marked", 5), ("padded", 6), ("plain", 4)]
    );
}

#[test]
fn a_file_is_refused_where_a_protected_root_lies_inside_the_skill() {
    let mut fixture = Fixture::new();
    fixture.valid("workspace/.claude/skills/s");
    fixture.write("workspace/.claude/skills/s/held/key", "secret");
    fixture
        .roots
        .protected
        .push(fixture.path("workspace/.claude/skills/s/held"));
    let loaded = fixture.load();
    let entry = loaded.catalog.get("s").unwrap();

    let refused = entry.open_file("held/key", &fixture.roots.protected);

    assert_eq!(refused.unwrap_err(), SkillFileError::Protected);
}

#[test]
fn the_open_itself_follows_no_link_below_the_skill() {
    use crate::bounded_file::open_beneath;

    let fixture = Fixture::new();
    fixture.write("root/dir/file", "x");
    fixture.write("outside/file", "x");
    fixture.link(fixture.path("outside"), "root/linked");
    fixture.link("dir/file", "root/alias");
    let root = fixture.path("root");

    assert!(open_beneath(&root, Path::new("dir/file")).is_ok());
    for path in ["linked/file", "alias"] {
        assert!(open_beneath(&root, Path::new(path)).is_err(), "{path}");
    }
}

#[test]
fn a_missing_home_and_missing_sources_are_silent() {
    let mut fixture = Fixture::new();
    fixture.roots.sources = PromptSourcePaths::default();
    fixture.roots.extra_roots = vec![fixture.path("absent")];

    let loaded = fixture.load();

    assert_eq!(names(&loaded), Vec::<&str>::new());
    assert_eq!(kinds(&loaded), []);
}
