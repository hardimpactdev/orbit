//! Runtime paths for a Process placed on an Instance.
use super::node::valid_user;

const WORKSPACE: &str = "/srv/workspace";

pub enum Placement<'a> {
    DevelopmentCheckout {
        checkout: &'a str,
        user: &'a str,
        laravel: bool,
    },
    DevelopmentContainer {
        project: &'a str,
        container: &'a str,
    },
    ProductionCheckout {
        checkout: &'a str,
        home: &'a str,
        user: &'a str,
        laravel: bool,
    },
    ProductionContainer {
        project: &'a str,
        container: &'a str,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Layout<'a> {
    pub directory: String,
    pub environment_file: String,
    pub user: &'a str,
    pub certificate_scope: Option<String>,
    pub container: Option<(&'a str, &'a str)>,
}

/// Project runtime paths for a qualified Instance placement. The caller owns
/// Instance lifecycle checks and resolves the serving production release.
pub fn project<'a>(
    instance: i64,
    placement: Placement<'a>,
    root: Option<&str>,
) -> laravel::Result<Layout<'a>> {
    let invalid = || laravel::abort_with(409, "process.target_unavailable");
    if instance <= 0 {
        return Err(invalid());
    }
    let (directory, environment_file, user, certificate_scope, container) = match placement {
        Placement::DevelopmentCheckout {
            checkout,
            user,
            laravel,
        } => {
            let directory = if laravel {
                application(checkout, root)
            } else {
                checkout.to_owned()
            };
            let environment_file = format!("{directory}/.env");
            (
                directory,
                environment_file,
                user,
                Some(format!("app-instance-{instance}")),
                None,
            )
        }
        Placement::ProductionCheckout {
            checkout,
            home,
            user,
            laravel,
        } => {
            if !checkout.starts_with(&format!("{home}/releases/")) {
                return Err(invalid());
            }
            let current = format!("{home}/current");
            let directory = if laravel {
                application(&current, root)
            } else {
                current
            };
            (directory, format!("{home}/.env"), user, None, None)
        }
        Placement::DevelopmentContainer { project, container } => {
            let directory = application(WORKSPACE, root);
            let environment_file = format!("{directory}/.env");
            (
                directory,
                environment_file,
                "www-data",
                None,
                Some((project, container)),
            )
        }
        Placement::ProductionContainer { project, container } => {
            let production_root = root.filter(|root| root.ends_with("/public"));
            let directory = application("/srv/workspace/current", production_root);
            let environment_file = format!("{directory}/.env");
            (
                directory,
                environment_file,
                "orbit",
                None,
                Some((project, container)),
            )
        }
    };
    if !safe_path(&directory)
        || !safe_path(&environment_file)
        || !valid_user(user)
        || container.is_some_and(|(project, name)| project.is_empty() || name.is_empty())
    {
        return Err(invalid());
    }
    Ok(Layout {
        directory,
        environment_file,
        user,
        certificate_scope,
        container,
    })
}

fn application(base: &str, root: Option<&str>) -> String {
    let base = base.trim_end_matches('/');
    let root = root.unwrap_or("");
    let root = root.strip_suffix("/public").unwrap_or(root);
    if matches!(root, "" | "." | "public") {
        base.to_owned()
    } else {
        format!("{base}/{root}")
    }
}

fn safe_path(path: &str) -> bool {
    !path.contains(['\n', '\r', '\0'])
        && path.strip_prefix('/').is_some_and(|relative| {
            relative
                .split('/')
                .all(|segment| !matches!(segment, "" | "." | ".."))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_checkout_and_guest_directories_by_placement() -> laravel::Result<()> {
        let dev = project(
            7,
            Placement::DevelopmentCheckout {
                checkout: "/home/orbit/dev",
                user: "orbit",
                laravel: true,
            },
            Some("monorepo/public"),
        )?;
        assert_eq!(dev.directory, "/home/orbit/dev/monorepo");
        assert_eq!(dev.environment_file, "/home/orbit/dev/monorepo/.env");
        assert_eq!(dev.certificate_scope.as_deref(), Some("app-instance-7"));
        let prod = project(
            7,
            Placement::ProductionCheckout {
                checkout: "/home/prod/releases/first",
                home: "/home/prod",
                user: "prod",
                laravel: true,
            },
            Some("monorepo/public"),
        )?;
        assert_eq!(prod.directory, "/home/prod/current/monorepo");
        assert_eq!(prod.environment_file, "/home/prod/.env");
        let guest = project(
            7,
            Placement::DevelopmentContainer {
                project: "orbit-instances",
                container: "instance-7",
            },
            Some("monorepo/public"),
        )?;
        assert_eq!(guest.directory, "/srv/workspace/monorepo");
        assert_eq!(guest.user, "www-data");
        let release = project(
            7,
            Placement::ProductionContainer {
                project: "orbit-releases",
                container: "instance-7-release",
            },
            Some("monorepo/public"),
        )?;
        assert_eq!(release.directory, "/srv/workspace/current/monorepo");
        assert_eq!(release.user, "orbit");
        Ok(())
    }
}
