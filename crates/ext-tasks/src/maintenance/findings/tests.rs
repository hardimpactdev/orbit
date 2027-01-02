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

/// An observation proves that a package is gone only when it tells of what had it.
#[test]
fn a_package_is_gone_only_where_its_record_was_read_again_or_is_gone_too() {
    let [composer, npm, pnpm] = Manifest::ALL;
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
    };
    let scan = |read: &[Manifest], absent: &[Manifest]| Scan {
        standing: Standing::Confirmed,
        evidence: Value::Null,
        parts: Vec::new(),
        observed: Some(Observed {
            installed: read
                .iter()
                .map(|one| Record {
                    manifest: one.path().to_owned(),
                    ecosystem: one.ecosystem(),
                    missing: Vec::new(),
                    extra: Vec::new(),
                })
                .collect(),
            absent: absent.iter().map(|one| one.path().to_owned()).collect(),
            ..Observed::default()
        }),
    };
    let of = Catalog::from(Ecosystem::Npm);
    for (one, read, absent, covered) in [
        // What npm had installed is not told by pnpm, or by nobody.
        (component(of, Some(true), &[npm]), &[npm][..], &[][..], true),
        (component(of, Some(true), &[npm]), &[pnpm], &[npm], true),
        (component(of, Some(true), &[npm]), &[], &[npm], true),
        (
            component(of, Some(true), &[npm]),
            &[pnpm, composer],
            &[],
            false,
        ),
        (component(of, Some(true), &[npm]), &[], &[pnpm], false),
        (component(of, Some(true), &[npm, pnpm]), &[npm], &[], false),
        // Only a lockfile had it, and nobody knew whether it was installed.
        (component(of, None, &[]), &[], &[], false),
        (component(of, None, &[]), &[composer], &[npm], false),
        (component(of, None, &[]), &[], &[npm, pnpm], true),
        (component(of, None, &[]), &[pnpm], &[], true),
        // It was known not to be, or its package manager records nothing.
        (component(of, Some(false), &[]), &[], &[], true),
        (component(Catalog::Cargo, None, &[]), &[], &[], true),
    ] {
        assert_eq!(
            scan(read, absent).covers(&one),
            covered,
            "{one:?} {read:?} {absent:?}"
        );
    }
}
