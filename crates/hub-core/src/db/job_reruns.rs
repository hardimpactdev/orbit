//! Which jobs of a run a later attempt ran again.
//!
//! GitHub gives every attempt its own job IDs and no link back, and a retry can be of one job, of the failed ones or of the whole
//! run. So each job of a later attempt stands for at most one earlier job, its own, as far as the facts of both tell which that
//! is. When they do not tell, the earlier jobs stay: one job told twice can be seen, and one that is gone cannot.

use std::collections::{BTreeMap, BTreeSet};

/// What is known of one job of one attempt. Times and labels are as they are stored, as they are only compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub attempt: i64,
    pub job_id: i64,
    /// `None` for a job stored before names were kept.
    pub name: Option<String>,
    pub labels: String,
    pub conclusion: Option<String>,
    pub runner_id: Option<i64>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

impl Ran {
    /// Whether `later` is this very job, listed with the new attempt without having run again.
    fn carried_over(&self, later: &Self) -> bool {
        self.job_id == later.job_id
            || self.started_at.is_some()
                && self.completed_at.is_some()
                && self.started_at == later.started_at
                && self.completed_at == later.completed_at
                && self.runner_id == later.runner_id
                && self.conclusion == later.conclusion
    }

    /// How likely a retry of a part of the run is of this job: a failed one is what people and the Hub retry, and a skipped one
    /// follows when it waited for that. `None` for one that succeeded or never ended.
    fn retried(&self) -> Option<Retried> {
        match self.conclusion.as_deref()? {
            "success" | "neutral" => None,
            "skipped" => Some(Retried::After),
            _ => Some(Retried::First),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retried {
    First,
    After,
}

/// The attempt and ID of each job of one run that a later attempt ran again.
pub fn replaced(jobs: &[Ran]) -> BTreeSet<(i64, i64)> {
    let mut attempts: BTreeMap<i64, Vec<&Ran>> = BTreeMap::new();
    for job in jobs {
        attempts.entry(job.attempt).or_default().push(job);
    }
    let mut replaced = BTreeSet::new();
    let mut latest: Vec<&Ran> = Vec::new();
    for later in attempts.into_values() {
        let gone = Match::of(&latest, &later);
        let mut gone = gone.into_iter();
        latest.retain(|job| {
            let gone = gone.next().unwrap_or(false);
            if gone {
                replaced.insert((job.attempt, job.job_id));
            }
            !gone
        });
        latest.extend(later);
    }
    replaced
}

/// The jobs before an attempt and those of it, and which of both are matched.
struct Match<'a> {
    earlier: &'a [&'a Ran],
    later: &'a [&'a Ran],
    gone: Vec<bool>,
    used: Vec<bool>,
}

impl<'a> Match<'a> {
    /// Which of `earlier` the jobs of `later` stand for.
    fn of(earlier: &'a [&'a Ran], later: &'a [&'a Ran]) -> Vec<bool> {
        let mut own = Self {
            earlier,
            later,
            gone: vec![false; earlier.len()],
            used: vec![false; later.len()],
        };
        if let [only] = earlier
            && only.name.is_none()
            && !later.is_empty()
        {
            // There was nothing else to run again.
            return vec![true];
        }
        own.carried_over();
        let names: BTreeSet<&str> = earlier
            .iter()
            .filter_map(|job| job.name.as_deref())
            .collect();
        for name in names {
            own.settle(Some(name));
        }
        own.settle(None);
        own.gone
    }

    fn take(&mut self, earlier: usize, later: usize) {
        self.gone[earlier] = true;
        self.used[later] = true;
    }

    fn carried_over(&mut self) {
        // By its name first, so that a job without one is left for a job that nothing else stands for.
        for named in [true, false] {
            for (at, later) in self.later.iter().enumerate() {
                let own = self.earlier.iter().enumerate().position(|(before, job)| {
                    let same = if named {
                        job.name.is_some() && job.name == later.name
                    } else {
                        job.name.is_none()
                    };
                    !self.gone[before] && same && job.carried_over(later)
                });
                if let Some(own) = own.filter(|_| !self.used[at]) {
                    self.take(own, at);
                }
            }
        }
    }

    /// Matches what is left of the jobs called `name`, or of those without a name, which any job can be.
    fn settle(&mut self, name: Option<&str>) {
        let open = |all: &[&Ran], matched: &[bool], any: bool| -> Vec<usize> {
            let jobs = all.iter().enumerate();
            jobs.filter(|(at, job)| !matched[*at] && (any || job.name.as_deref() == name))
                .map(|(at, _)| at)
                .collect()
        };
        let before = open(self.earlier, &self.gone, false);
        let mut after = open(self.later, &self.used, name.is_none());
        if before.is_empty() || after.is_empty() {
            return;
        }
        // Each has its own, by name, or the whole run was run again as it was.
        if name.is_some() && before.len() <= after.len()
            || name.is_none() && self.labels(&before, false) == self.labels(&after, true)
        {
            for (before, after) in before.into_iter().zip(after) {
                self.take(before, after);
            }
            return;
        }
        for kind in [Retried::First, Retried::After] {
            let retried = before.iter().copied();
            let retried = retried.filter(|at| self.earlier[*at].retried() == Some(kind));
            let retried: Vec<usize> = retried.collect();
            if retried.len() > after.len() {
                self.settle_by_labels(&retried, &after);
                return;
            }
            let taken = after.drain(..retried.len()).collect::<Vec<_>>();
            for (before, after) in retried.into_iter().zip(taken) {
                self.take(before, after);
            }
        }
    }

    /// More failed than were run again. Where as many ask for the same runner as before, those are the ones.
    fn settle_by_labels(&mut self, before: &[usize], after: &[usize]) {
        for labels in self
            .labels(before, false)
            .into_iter()
            .collect::<BTreeSet<_>>()
        {
            let of = |all: &[&Ran], some: &[usize]| -> Vec<usize> {
                let some = some.iter().copied();
                some.filter(|at| all[*at].labels == labels).collect()
            };
            let (before, after) = (of(self.earlier, before), of(self.later, after));
            if before.len() <= after.len() {
                for (before, after) in before.into_iter().zip(after) {
                    self.take(before, after);
                }
            }
        }
    }

    fn labels(&self, some: &[usize], later: bool) -> Vec<&'a str> {
        let all = if later { self.later } else { self.earlier };
        let mut labels: Vec<&str> = some.iter().map(|at| &*all[*at].labels).collect();
        labels.sort_unstable();
        labels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ran(attempt: i64, job_id: i64, name: Option<&str>, label: &str, conclusion: &str) -> Ran {
        Ran {
            attempt,
            job_id,
            name: name.map(Into::into),
            labels: label.into(),
            conclusion: Some(conclusion.into()),
            runner_id: Some(5),
            started_at: Some(format!("start {job_id}")),
            completed_at: Some(format!("end {job_id}")),
        }
    }

    fn gone(jobs: &[Ran]) -> Vec<i64> {
        replaced(jobs).into_iter().map(|(_, job)| job).collect()
    }

    #[test]
    fn labels_tell_which_of_several_failures_was_run_again() {
        let jobs = [
            ran(1, 1, None, "linux", "failure"),
            ran(1, 2, None, "mac", "failure"),
            ran(1, 3, None, "linux", "success"),
            ran(2, 11, Some("app"), "mac", "success"),
        ];
        assert_eq!(gone(&jobs), [2]);
    }

    #[test]
    fn what_was_skipped_after_a_failure_goes_with_it() {
        let jobs = [
            ran(1, 1, None, "linux", "success"),
            ran(1, 2, None, "linux", "failure"),
            ran(1, 3, None, "linux", "skipped"),
            ran(2, 12, Some("test"), "linux", "success"),
            ran(2, 13, Some("deploy"), "linux", "success"),
        ];
        assert_eq!(gone(&jobs), [2, 3]);
        // While only the first of them is listed yet.
        assert_eq!(gone(&jobs[..4]), [2]);
    }

    #[test]
    fn another_name_and_a_new_job_replace_nothing() {
        let jobs = [
            ran(1, 1, Some("a"), "linux", "failure"),
            ran(1, 2, Some("b"), "linux", "success"),
            ran(2, 11, Some("a"), "linux", "success"),
            ran(2, 12, Some("c"), "linux", "success"),
        ];
        assert_eq!(gone(&jobs), [1]);
        assert_eq!(gone(&jobs[..2]), [0; 0]);
    }

    #[test]
    fn a_success_that_one_of_several_retries_could_be_of_stays() {
        let jobs = [
            ran(1, 1, None, "linux", "success"),
            ran(1, 2, None, "linux", "success"),
            ran(2, 11, Some("a"), "linux", "success"),
        ];
        assert_eq!(gone(&jobs), [0; 0]);
        // The only job of its run is the one.
        assert_eq!(gone(&[jobs[0].clone(), jobs[2].clone()]), [1]);
    }
}
