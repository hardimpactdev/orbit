use super::*;
use std::{
    collections::BTreeSet,
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
};

#[test]
fn selects_the_highest_eligible_php_and_distinguishes_invalid_constraints() {
    for (requirement, expected) in [
        (None, Ok("8.5")),
        (Some("^8.4"), Ok("8.5")),
        (Some("~v8.4.0"), Ok("8.4")),
        (Some(">=8.4, <8.5 || 7.*"), Ok("8.4")),
        (Some("^9"), Err(ConstraintError::Unsupported)),
        (Some("* || invalid"), Err(ConstraintError::Invalid)),
        (Some("8.4 - 8.5"), Ok("8.5")),
        (Some("8.4.x-dev"), Err(ConstraintError::Unsupported)),
        (Some("!=8.5"), Ok("8.4")),
    ] {
        assert_eq!(select(requirement), expected, "{requirement:?}");
    }
}

fn repository_requirements(repo: &Path) -> BTreeSet<String> {
    // Read tracked manifests and inline fixture JSON, including PHP arrays that
    // are encoded as composer.json by a fixture at runtime.
    let paths = Command::new("git")
        .args(["grep", "-I", "-l", "-z", "-e", "require", "HEAD"])
        .current_dir(repo)
        .output()
        .expect("list the tracked fixture files");
    assert!(paths.status.success());
    let extractor = regex(
        r#"["']require["']\s*(?::|=>)\s*[\[{][^}\]]*?["']php["']\s*(?::|=>)\s*["']([^"']*)["']"#,
    );
    let mut corpus = BTreeSet::new();
    for path in paths
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let path = std::str::from_utf8(path)
            .unwrap()
            .strip_prefix("HEAD:")
            .unwrap();
        let text = std::fs::read_to_string(repo.join(path)).unwrap_or_default();
        if path.ends_with("composer.json")
            && let Ok(document) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(requirement) = document["require"]["php"].as_str()
        {
            corpus.insert(requirement.to_owned());
        }
        let unescaped = text.replace("\\\"", "\"").replace("\\'", "'");
        for matched in extractor.captures_iter(unescaped.as_bytes()).flatten() {
            corpus.insert(group(&matched, 1).unwrap().to_owned());
        }
    }
    assert!(corpus.contains("^8.5"));
    assert!(corpus.contains("~8.4.0"));
    corpus
}

#[test]
#[ignore = "requires PHP and the Gateway's installed Composer vendors"]
fn differential_against_composer_semver() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut corpus = repository_requirements(&repo);
    for version in [
        "0",
        "7.4",
        "8",
        "8.3",
        "8.4",
        "8.4.0",
        "8.4.1",
        "8.5",
        "8.5.0",
        "8.5.1",
        "9",
        "8.4.0.0",
        "v8.4",
        "V8.5.0",
        "8.4-dev",
        "8.5.0-dev",
        "8.5RC1",
        "8.4.0-alpha3",
        "8.5.0p1",
        "8.5.0+build.meta",
        "8.5.0-stable",
        "8.5.0-STABLE",
        "8.4.x-dev",
        "8.5.x-dev",
        "8.x-dev",
        "dev-main",
        "dev-main#abc",
        "dev-main as 8.5.x-dev",
        "legacy-dev",
        "2025-01-02",
        "8.*",
        "8.4.*",
        "v8.5.x",
        "8.5.0.*",
        "*",
        "vX",
        "x.*",
        "foo",
    ] {
        for op in [
            "", "=", "==", "!=", "<>", "<", "<=", ">", ">=", "^", "~", "~>",
        ] {
            for flag in ["", "@stable", "@dev", "@RC", "@beta"] {
                corpus.insert(format!("{op}{version}{flag}"));
            }
        }
    }
    for low in ["7", "8", "8.4", "8.4.0", "v8.4-dev", "8.5", "8.5.1"] {
        for high in [
            "8", "8.4", "8.4.0", "8.5", "8.5.0", "8.5.1", "9", "v8.5-dev",
        ] {
            corpus.insert(format!("{low} - {high}"));
            for join in [",", ", ", " ", "  ", " || ", "|"] {
                corpus.insert(format!(">= {low}{join}< {high}"));
            }
        }
    }
    corpus.extend(
        [
            "",
            " ",
            "8.4\t|| 8.5",
            "8.4\n",
            "^ 8.4",
            "|| 8.5",
            "8.4 ||",
            "@dev",
            "8.4 || garbage",
            "* || ~>8.5",
            "< 8.5, >= 8.4",
            "8.4.x-dev#abc",
            "8.4 - 8.5, !=8.5",
            "8.4 . 8.5",
            "8.4.0.0.0",
            "8.4.0-",
            "8.4,,8.5",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    let requirements: Vec<_> = corpus.into_iter().collect();
    let mut php = Command::new("php")
        .current_dir(repo.join("apps/gateway"))
        .args(["-r", r#"
            require 'vendor/autoload.php';
            $validator = new App\Domain\Tools\VersionConstraint();
            $selection = new App\Domain\Instances\InstancePhpVersionCatalog();
            $rows = [];
            foreach (json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR) as $constraint) {
                if (!$validator->isValid($constraint)) {
                    $rows[] = ['invalid'];
                    continue;
                }
                $php84 = Composer\Semver\Semver::satisfies('8.4.0', $constraint);
                $php85 = Composer\Semver\Semver::satisfies('8.5.0', $constraint);
                try {
                    $selected = $selection->select($constraint);
                } catch (InvalidArgumentException $exception) {
                    $selected = 'unsupported';
                }
                $rows[] = [$php84, $php85, $selected];
            }
            echo json_encode($rows, JSON_THROW_ON_ERROR);
        "#])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn().expect("start the Composer oracle");
    php.stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&requirements).unwrap())
        .unwrap();
    let oracle = php.wait_with_output().unwrap();
    assert!(oracle.status.success(), "Composer oracle failed");
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&oracle.stdout).unwrap();
    assert_eq!(rows.len(), requirements.len());
    let mut differences = Vec::new();
    for (requirement, php) in requirements.iter().zip(rows) {
        let rust = match compatibility(requirement) {
            Ok(matched) => serde_json::json!([
                matched.php84,
                matched.php85,
                matched.select().unwrap_or("unsupported")
            ]),
            Err(ConstraintError::Invalid) => serde_json::json!(["invalid"]),
            Err(ConstraintError::Unsupported) => unreachable!(),
        };
        if rust != php {
            differences.push(format!("{requirement:?}: Rust {rust}, Composer {php}"));
        }
    }
    assert!(
        differences.is_empty(),
        "{} of {} constraints differed:\n{}",
        differences.len(),
        requirements.len(),
        differences.join("\n")
    );
    eprintln!("Matched Composer over {} constraints", requirements.len());
}
