//! The import against a recorded answer set of the source Gateway, never a live one.

use axum::http::Method;
use chrono::Utc;
use laravel::Application;
use laravel::http::client;
use serde_json::{Value, json};

use super::{Outcome, Report, project_instructions};
use crate::db::projects::{self as pdb, ProjectFields};

const SOURCE: &str = "https://gateway.orbit.test";

/// Answers every recorded request with its recorded body and refuses any other request.
fn recorded() -> client::HttpFake {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/old-orbit-agent-documents.json")).unwrap();
    let mut http = client::fake().prevent_stray_requests();
    for (path, body) in fixture["responses"].as_object().unwrap() {
        http = http.with(&format!("{SOURCE}{path}"), body.clone());
    }
    http
}

async fn project(slug: &str, instructions: Option<&str>) {
    pdb::insert_project(
        &ProjectFields {
            name: slug.into(),
            slug: slug.into(),
            code: slug[..3].to_uppercase(),
            kind: "laravel-app".into(),
            repository_url: Some(format!("https://github.com/acme/{slug}.git")),
            repository_identity: Some(format!("github.com/acme/{slug}")),
            source_access: "github_app".into(),
            default_branch: None,
            root: Some("public".into()),
            node: None,
            instructions: instructions.map(str::to_owned),
            mail: orbit_proto::DevelopmentMail::default(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
}

async fn instructions(slug: &str) -> Option<String> {
    pdb::get_project(slug).await.unwrap().unwrap().instructions
}

fn report(slug: &str, outcome: Outcome, skills: &[&str]) -> Report {
    Report {
        slug: slug.into(),
        outcome,
        skills_left_out: skills.iter().map(|s| (*s).to_owned()).collect(),
    }
}

#[laravel::test(app = crate::app::testing)]
async fn copies_agents_md_into_instructions_and_only_reads_the_source(_app: Application) {
    let http = recorded();
    project("shop", None).await;
    project("blog", None).await;
    project("docs", Some("# Docs\n\nWritten here.\n")).await;
    project("cli", None).await;

    let reports = project_instructions(&format!("{SOURCE}/")).await.unwrap();
    assert_eq!(
        reports,
        [
            report("shop", Outcome::Imported, &["deploy", "review"]),
            report("blog", Outcome::NoInstructions, &[]),
            report("panel", Outcome::NotInGateway, &[]),
            report("docs", Outcome::Conflict, &[]),
            report(
                "cli",
                Outcome::Invalid(
                    "must be text without control characters other than tabs and line ends".into()
                ),
                &[]
            ),
        ]
    );
    assert_eq!(
        instructions("shop").await.as_deref(),
        Some(
            "# Shop\n\n- Run `composer check` before you push.\n- Money is stored in cents; never use floats.\n"
        )
    );
    assert_eq!(instructions("blog").await, None);
    assert_eq!(
        instructions("docs").await.as_deref(),
        Some("# Docs\n\nWritten here.\n")
    );
    assert_eq!(instructions("cli").await, None);

    // Read calls only, and none for a Project the Gateway does not have.
    let sent = http.sent();
    assert!(sent.iter().all(|r| r.method() == Method::GET), "{sent:?}");
    assert!(sent.iter().all(|r| !r.url().contains("/projects/94/")));

    // The report is one JSON object per Project.
    assert_eq!(
        serde_json::to_value(&reports[0]).unwrap(),
        json!({"slug": "shop", "result": "imported", "skills_left_out": ["deploy", "review"]})
    );
    assert_eq!(
        serde_json::to_value(&reports[2]).unwrap(),
        json!({"slug": "panel", "result": "not_in_gateway"})
    );

    // A second run finds the text in place.
    let again = project_instructions(SOURCE).await.unwrap();
    assert_eq!(
        again[0],
        report("shop", Outcome::Unchanged, &["deploy", "review"])
    );
}

#[laravel::test(app = crate::app::testing)]
async fn a_failed_source_read_stops_the_import(_app: Application) {
    let _http = client::fake()
        .prevent_stray_requests()
        .with(&format!("{SOURCE}/api/v1/projects"), 403);
    assert!(project_instructions(SOURCE).await.is_err());
}
