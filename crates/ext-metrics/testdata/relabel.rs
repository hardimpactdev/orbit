//! What Prometheus stores of a scrape, for the tests of Metrics and of the Hub.

use std::collections::BTreeMap;

/// The labels of each series in a scrape of cAdvisor, with the labels of its target, an address and port.
pub(crate) fn scraped(text: &str, target: &str) -> Vec<BTreeMap<String, String>> {
    let label = regex::Regex::new(r#"([a-z_A-Z0-9]+)="([^"]*)""#).unwrap();
    let series = text.lines().map(|line| {
        let name = line.split(['{', ' ']).next().unwrap();
        let pairs = label.captures_iter(line);
        pairs
            .map(|pair| (pair[1].to_owned(), pair[2].to_owned()))
            .chain([
                ("__name__".into(), name.into()),
                ("job".into(), "cadvisor".into()),
                ("instance".into(), target.into()),
            ])
            .collect()
    });
    series.collect()
}

/// Applies the scrape's rules of a Prometheus configuration as Prometheus does: a regex matches the whole joined value, an empty label is none, and
/// a dropped series is `None`.
pub(crate) fn relabel(
    config: &str,
    mut labels: BTreeMap<String, String>,
) -> Option<BTreeMap<String, String>> {
    let config: serde_yaml_ng::Value = serde_yaml_ng::from_str(config).unwrap();
    let steps = &config["scrape_configs"][0]["metric_relabel_configs"];
    for step in steps.as_sequence().into_iter().flatten() {
        let sources = step["source_labels"].as_sequence().unwrap().iter();
        let values: Vec<_> = sources
            .map(|label| labels.get(label.as_str().unwrap()).map_or("", |v| v))
            .collect();
        let pattern = format!("^(?s:{})$", step["regex"].as_str().unwrap());
        if !regex::Regex::new(&pattern)
            .unwrap()
            .is_match(&values.join(";"))
        {
            continue;
        }
        match step["action"].as_str() {
            Some("drop") => return None,
            None => {
                let target = step["target_label"].as_str().unwrap().to_owned();
                match step["replacement"].as_str().unwrap() {
                    "" => drop(labels.remove(&target)),
                    value => drop(labels.insert(target, value.into())),
                }
            }
            Some(action) => panic!("unknown action {action}"),
        }
    }
    Some(labels)
}
