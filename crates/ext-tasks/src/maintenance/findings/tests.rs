use orbit_proto::{
    dependencies::{Ecosystem, Installed as Record, Manifest, Observed},
    packages::{Candidate, Installed, Origin, Source},
};

use super::*;

fn from(origin: &str) -> Origin {
    Origin {
        origin: origin.into(),
        channel: None,
    }
}

fn apt(release: &str, provenance: &[&str], offered: &[&str]) -> Installed {
    Installed {
        version: "1:9.6p1-3+b1".into(),
        source: Some(Source {
            name: "openssh".into(),
            version: Some("1:9.6p1-3".into()),
        }),
        release: Some(release.into()),
        provenance: provenance.iter().map(|origin| from(origin)).collect(),
        candidate: Some(Some(Candidate {
            version: "1:9.6p1-4".into(),
            checked_at: None,
            provenance: offered.iter().map(|origin| from(origin)).collect(),
        })),
        ..Installed::default()
    }
}

/// The advisories of a distribution are about the source package that its own archive has for a release, and about nothing else.
#[test]
fn a_host_package_has_advisories_only_where_its_publisher_is_proven() {
    const DEBIAN: &str = "Debian GNU/Linux 12";
    const UBUNTU: &str = "Ubuntu 24.04";
    let named = |one: &Installed| {
        let subject = place::subject("apt", "openssh-server", one)?;
        assert_eq!(
            (&*subject.name, &*subject.version),
            ("openssh", "1:9.6p1-3")
        );
        Some((subject.catalog, subject.release.unwrap()))
    };
    let debian = Some((Catalog::Debian, "12".to_owned()));
    let ubuntu = Some((Catalog::Ubuntu, "24.04".to_owned()));
    for (release, provenance, offered, expected) in [
        (
            DEBIAN,
            &["http://deb.debian.org/debian"][..],
            &[][..],
            debian,
        ),
        (
            UBUNTU,
            &["https://security.ubuntu.com/ubuntu"],
            &[],
            ubuntu.clone(),
        ),
        (
            UBUNTU,
            &["http://de.archive.ubuntu.com:80/ubuntu"],
            &[],
            ubuntu.clone(),
        ),
        // The archive has moved on to a newer version, which is the one most likely to fix something.
        (UBUNTU, &[], &["http://archive.ubuntu.com/ubuntu"], ubuntu),
        // Nobody has it, another archive has it too or alone, or it is for another distribution.
        (UBUNTU, &[], &[], None),
        (
            UBUNTU,
            &[
                "http://archive.ubuntu.com/ubuntu",
                "https://ppa.example/ssh",
            ],
            &[],
            None,
        ),
        (
            UBUNTU,
            &["https://ppa.example/ssh"],
            &["http://archive.ubuntu.com/ubuntu"],
            None,
        ),
        (
            UBUNTU,
            &["http://evil-archive.ubuntu.com.example/ubuntu"],
            &[],
            None,
        ),
        (UBUNTU, &["http://notarchive.ubuntu.com/ubuntu"], &[], None),
        (DEBIAN, &["http://archive.ubuntu.com/ubuntu"], &[], None),
        (
            "Linux Mint 22",
            &["http://archive.ubuntu.com/ubuntu"],
            &[],
            None,
        ),
    ] {
        let one = apt(release, provenance, offered);
        assert_eq!(
            named(&one),
            expected,
            "{release} {provenance:?} {offered:?}"
        );
    }

    let core = Installed {
        provenance: vec![from("homebrew/core")],
        ..apt("macOS 27.0", &[], &[])
    };
    let upstream = |manager: &str, name: &str, one: &Installed| {
        let subject = place::subject(manager, name, one)?;
        Some((subject.catalog, subject.name, subject.release))
    };
    let fd = Some((Catalog::Cargo, "fd-find".to_owned(), None));
    assert_eq!(upstream("brew", "fd", &core), fd);
    // The same name elsewhere, a formula that no table names, a cask, and managers that do not tell their registry.
    let tap = Installed {
        provenance: vec![from("someone/tap")],
        ..core.clone()
    };
    assert_eq!(upstream("brew", "fd", &tap), None);
    for (manager, name) in [
        ("brew", "time"),
        ("brew-cask", "fd"),
        ("vp", "typescript"),
        ("composer", "composer/composer"),
        ("mas", "1091189122"),
    ] {
        assert_eq!(upstream(manager, name, &core), None, "{manager} {name}");
    }
    let without_source = Installed {
        source: None,
        ..core
    };
    assert_eq!(upstream("brew", "fd", &without_source), None);
}

/// An observation proves that a package is gone only when what had it was read again, or the folder that it was in is gone.
#[test]
fn a_package_is_gone_only_where_what_had_it_was_read_again_or_its_folder_is_gone() {
    let [composer, npm, pnpm] = Manifest::ALL;
    let (modules, vendor) = (npm.folder(), composer.folder());
    let of = Catalog::from(Ecosystem::Npm);
    let component = |catalog, installed, manifests: &[Manifest]| Component {
        catalog: Some(catalog),
        name: "example".into(),
        version: "1.0.0".into(),
        subject: "example".into(),
        release: None,
        subject_version: "1.0.0".into(),
        architecture: None,
        manager: None,
        tool_id: None,
        installed,
        manifests: manifests.iter().map(|one| one.path().to_owned()).collect(),
        advisories: BTreeMap::new(),
        unverified: false,
        observation: None,
    };
    let paths = |records: &[Manifest]| {
        let records = records.iter();
        records.map(|one| one.path().to_owned()).collect::<Vec<_>>()
    };
    let scan = |locked: &[Catalog], read: &[Manifest], absent: &[Manifest], gone: &[&str]| {
        let installed = read.iter().map(|one| Record {
            manifest: one.path().to_owned(),
            ecosystem: one.ecosystem(),
            missing: Vec::new(),
            extra: Vec::new(),
        });
        Scan {
            standing: Standing::Confirmed,
            evidence: Value::Null,
            parts: Vec::new(),
            installation: Some(place::Installation {
                locked: locked.iter().copied().collect(),
                observed: Observed {
                    installed: installed.collect(),
                    absent: paths(absent),
                    gone: gone.iter().map(|folder| (*folder).to_owned()).collect(),
                    ..Observed::default()
                },
            }),
        }
    };
    let by_npm = || component(of, Some(true), &[npm]);
    let only_locked = || component(of, None, &[]);
    let not_installed = || component(of, Some(false), &[]);
    for (one, locked, read, absent, gone, covered) in [
        // What npm had installed is told by its record. Without that file the packages can still be there.
        (by_npm(), &[][..], &[npm][..], &[][..], &[][..], true),
        (by_npm(), &[of], &[], &[npm, pnpm], &[], false),
        (by_npm(), &[of], &[pnpm], &[npm], &[], false),
        (by_npm(), &[], &[composer], &[npm], &[vendor], false),
        (by_npm(), &[], &[], &[npm, pnpm], &[modules], true),
        (
            component(of, Some(true), &[npm, pnpm]),
            &[of],
            &[npm],
            &[],
            &[],
            false,
        ),
        // What only a lockfile had is told by a lockfile, unless there is a record that could not be read.
        (only_locked(), &[of], &[], &[npm, pnpm], &[], true),
        (only_locked(), &[of], &[], &[npm], &[], false),
        (only_locked(), &[of], &[npm], &[], &[], false),
        (only_locked(), &[], &[], &[npm, pnpm], &[], false),
        (
            only_locked(),
            &[Catalog::Composer],
            &[composer],
            &[npm, pnpm],
            &[],
            false,
        ),
        (only_locked(), &[], &[npm], &[pnpm], &[], true),
        (only_locked(), &[], &[], &[npm, pnpm], &[modules], true),
        // That it was not installed is known only of the release before.
        (not_installed(), &[of], &[], &[], &[], true),
        (not_installed(), &[], &[], &[npm, pnpm], &[], false),
        // Cargo leaves no record and no folder.
        (
            component(Catalog::Cargo, None, &[]),
            &[Catalog::Cargo],
            &[],
            &[],
            &[],
            true,
        ),
        (
            component(Catalog::Cargo, None, &[]),
            &[],
            &[],
            &[],
            &[modules, vendor],
            false,
        ),
    ] {
        let scan = scan(locked, read, absent, gone);
        assert_eq!(scan.covers(&one), covered, "{one:?} {scan:?}");
    }
}

/// Two findings of one place that turn out to be of one advisory keep each observation of a package apart, as either of them does.
#[test]
fn united_findings_keep_an_installation_beside_the_lockfile() {
    let component = |id: &str, manifests: &[&str]| Component {
        catalog: Some(Catalog::Npm),
        name: "example".into(),
        version: "1.0.0".into(),
        subject: "example".into(),
        release: None,
        subject_version: "1.0.0".into(),
        architecture: None,
        manager: None,
        tool_id: None,
        installed: (!manifests.is_empty()).then_some(true),
        manifests: manifests.iter().map(|path| (*path).to_owned()).collect(),
        advisories: BTreeMap::from([(id.to_owned(), None)]),
        unverified: false,
        observation: None,
    };
    let kept = |id: &str| Component {
        unverified: true,
        observation: Some(json!({"deployment_id": 1})),
        ..component(id, &["npm"])
    };
    let with_both = |one: Component| Component {
        advisories: BTreeMap::from([("A".to_owned(), None), ("B".to_owned(), None)]),
        ..one
    };
    assert_eq!(
        together(
            vec![component("A", &[]), kept("A")],
            vec![component("B", &[]), kept("B")]
        ),
        [with_both(component("A", &[])), with_both(kept("A"))]
    );
    assert_eq!(
        together(vec![component("A", &[])], vec![kept("B")]),
        [component("A", &[]), kept("B")]
    );
    // What one of them has seen now is verified for both.
    let seen = component("B", &["npm"]);
    assert_eq!(
        together(vec![kept("A")], vec![seen.clone()]),
        [with_both(seen)]
    );
}
