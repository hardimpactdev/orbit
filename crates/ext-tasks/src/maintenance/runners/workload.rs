use std::collections::BTreeMap;

use orbit_extension::{
    DockerProcess, DockerRestart, DockerStartup, HealthCheck, Secret, StartProcess,
};

use super::store::Runner;

// The official multi-platform GitHub Actions runner image.
const IMAGE: &str = "ghcr.io/actions/actions-runner@sha256:6d0b2d80d80f143f77dcb676e50920100bbb547e39e883454d57f45ab8c31300";
const TOKEN: &str = "ACTIONS_RUNNER_INPUT_TOKEN";
const BOOTSTRAP: &str = r#"
set -eu
if [ ! -s .runner ]; then
    ./config.sh --unattended --replace --url "$RUNNER_URL" --name "$RUNNER_NAME" --labels orbit-ci >/dev/null 2>&1
fi
unset ACTIONS_RUNNER_INPUT_TOKEN
exec ./run.sh
"#;

pub(super) fn spec(node: &str, runner: &Runner, token: Secret) -> DockerProcess {
    DockerProcess {
        node: node.into(),
        name: runner.name.clone(),
        image: IMAGE.into(),
        environment: BTreeMap::from([
            (
                "RUNNER_URL".into(),
                Secret::new(format!("https://github.com/{}", runner.repository)),
            ),
            ("RUNNER_NAME".into(), Secret::new(&runner.name)),
            (TOKEN.into(), token),
        ]),
        ports: Vec::new(),
        volumes: Vec::new(),
        restart_policy: Some(DockerRestart::UnlessStopped),
        health_check: Some(HealthCheck {
            command: ["test", "-s", "/home/runner/.runner"]
                .map(str::to_owned)
                .into(),
            timeout_seconds: Some(60),
        }),
        startup: Some(DockerStartup {
            command: Some(["/bin/bash", "-c", BOOTSTRAP].map(str::to_owned).into()),
            files: BTreeMap::new(),
            host_network: false,
            host_inspection: None,
            healthcheck_command: None,
            check_command: None,
        }),
        start: StartProcess::Running,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_uses_secret_environment_and_no_host_mounts() {
        let runner = Runner {
            project: 7,
            name: "fixture-runner".into(),
            repository: "acme/repo".into(),
        };
        let spec = spec("build", &runner, Secret::new("one-shot-fixture"));
        assert!(!format!("{spec:?}").contains("one-shot-fixture"));
        assert_eq!(spec.environment[TOKEN].expose(), "one-shot-fixture");
        assert_eq!(spec.ports, []);
        assert_eq!(spec.volumes, []);
        let startup = spec.startup.unwrap();
        assert!(!startup.host_network);
        assert!(startup.host_inspection.is_none());
        let command = startup.command.unwrap().join(" ");
        assert!(!command.contains("--token"));
        assert!(command.contains("unset ACTIONS_RUNNER_INPUT_TOKEN\nexec ./run.sh"));
    }
}
