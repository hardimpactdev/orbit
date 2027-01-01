//! Which jobs of a run a later attempt ran again.
//!
//! GitHub gives every attempt its own job IDs and no link back. A retry can be of the whole run, of what failed or of any one job,
//! also one that passed, and the jobs that need it follow. An attempt can also list the jobs that it left alone. So neither how
//! many jobs came again nor how they ended before tells which they were, and neither do their labels, which a full pool changes
//! from one attempt to the next.
//!
//! A job is therefore replaced only when what is stored leaves no other way. Otherwise it stays beside the later ones: a job told
//! twice can be seen, and one that is gone cannot.

use std::collections::{BTreeMap, BTreeSet};

/// What is known of one job of one attempt. Times are as they are stored, as they are only compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub attempt: i64,
    pub job_id: i64,
    /// `None` for a job stored before names were kept.
    pub name: Option<String>,
    pub conclusion: Option<String>,
    pub runner_id: Option<i64>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    /// Whether its attempt ended, so that all of its jobs are stored.
    pub ended: bool,
}

/// When and where a job ran and how it ended. An attempt that lists it again without having run it keeps all of that, and no job
/// that it did run has the times of one before.
type Past<'a> = (&'a str, &'a str, Option<i64>, Option<&'a str>);

impl Ran {
    fn past(&self) -> Option<Past<'_>> {
        Some((
            self.started_at.as_deref()?,
            self.completed_at.as_deref()?,
            self.runner_id,
            self.conclusion.as_deref(),
        ))
    }
}

/// The attempt and ID of each job of one run that a later attempt is known to stand for.
pub fn replaced(jobs: &[Ran]) -> BTreeSet<(i64, i64)> {
    let mut attempts: BTreeMap<i64, Vec<&Ran>> = BTreeMap::new();
    for job in jobs {
        attempts.entry(job.attempt).or_default().push(job);
    }
    let mut replaced = BTreeSet::new();
    let mut latest: Vec<&Ran> = Vec::new();
    // Whether `latest` has every job of the run: no attempt before is missing or was only partly read.
    let mut whole = true;
    for (before, (attempt, later)) in (1..).zip(attempts) {
        whole &= attempt == before;
        let gone = gone(&latest, &later, whole);
        latest.retain(|job| {
            let key = (job.attempt, job.job_id);
            let gone = gone.contains(&key);
            if gone {
                replaced.insert(key);
            }
            !gone
        });
        whole &= later.iter().all(|job| job.ended);
        latest.extend(later);
    }
    replaced
}

/// Which of `earlier`, which are all jobs of the run when `whole`, those of the next attempt stand for.
fn gone(earlier: &[&Ran], later: &[&Ran], whole: bool) -> BTreeSet<(i64, i64)> {
    let mut gone = BTreeSet::new();
    let mut left: Vec<&Ran> = earlier.to_vec();
    let mut again: Vec<&Ran> = Vec::new();
    let mut carried: BTreeMap<Past<'_>, Vec<&Ran>> = BTreeMap::new();
    for job in later {
        let past = job.past();
        match past.filter(|_| earlier.iter().any(|one| one.past() == past)) {
            Some(past) => carried.entry(past).or_default().push(job),
            None => again.push(job),
        }
    }
    let key = |job: &Ran| (job.attempt, job.job_id);

    // A job that is listed again is one of those with its past. They are all listed when there are as many, and else the one that
    // has its name, when no other can have it.
    for (past, listed) in carried {
        let same: Vec<&Ran> = left
            .iter()
            .copied()
            .filter(|one| one.past() == Some(past))
            .collect();
        for one in &same {
            let named = |job: &&&Ran| job.name.is_some() && job.name == one.name;
            let only = same.iter().all(|other| other.name.is_some())
                && same.iter().filter(named).count() == 1
                && listed.iter().filter(named).count() > 0;
            if listed.len() >= same.len() || only {
                gone.insert(key(one));
            }
        }
    }
    left.retain(|one| !gone.contains(&key(one)));

    // The attempt ran something that had been there, and everything else was left alone.
    if let [only] = *left
        && whole
        && !again.is_empty()
    {
        gone.insert(key(only));
        return gone;
    }
    // A name tells which job it is, unless two have it. One without a name can have any.
    if left.iter().any(|one| one.name.is_none()) {
        return gone;
    }
    for one in &left {
        let same = |job: &&&Ran| job.name == one.name;
        if left.iter().filter(same).count() == 1 && again.iter().filter(same).count() > 0 {
            gone.insert(key(one));
        }
    }
    gone
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ran(attempt: i64, job_id: i64, name: Option<&str>, conclusion: &str) -> Ran {
        Ran {
            attempt,
            job_id,
            name: name.map(Into::into),
            conclusion: Some(conclusion.into()),
            runner_id: Some(5),
            started_at: Some(format!("start {job_id}")),
            completed_at: Some(format!("end {job_id}")),
            ended: true,
        }
    }

    /// `job` as a later attempt lists it that did not run it.
    fn listed_again(job: &Ran, attempt: i64, job_id: i64, name: Option<&str>) -> Ran {
        Ran {
            attempt,
            job_id,
            name: name.map(Into::into),
            ..job.clone()
        }
    }

    fn gone(jobs: &[Ran]) -> Vec<i64> {
        replaced(jobs).into_iter().map(|(_, job)| job).collect()
    }

    const NONE: [i64; 0] = [];

    #[test]
    fn a_name_tells_until_two_can_have_it() {
        let a = ran(1, 1, Some("a"), "failure");
        let b = ran(1, 2, Some("b"), "success");
        let again = [
            ran(2, 11, Some("a"), "success"),
            ran(2, 12, Some("c"), "success"),
        ];
        let run = |more: &[Ran]| [&[a.clone(), b.clone()], more, &again].concat();
        assert_eq!(gone(&run(&[])), [1]);
        assert_eq!(gone(&run(&[ran(1, 3, Some("a"), "success")])), NONE);
        assert_eq!(gone(&run(&[ran(1, 3, None, "success")])), NONE);
        assert_eq!(gone(&[a, b]), NONE);
    }

    #[test]
    fn the_only_job_that_is_left_was_run_again() {
        let (one, other) = (ran(1, 1, None, "success"), ran(1, 2, None, "failure"));
        let again = ran(2, 12, Some("b"), "success");
        assert_eq!(gone(&[one.clone(), again.clone()]), [1]);
        assert_eq!(gone(&[one.clone(), other.clone(), again.clone()]), NONE);
        let listed = listed_again(&one, 2, 11, Some("a"));
        assert_eq!(
            gone(&[one.clone(), other.clone(), listed.clone(), again.clone()]),
            [1, 2]
        );
        // Nothing was run again yet, so the other one can come or be left alone.
        assert_eq!(gone(&[one.clone(), other, listed]), [1]);

        // Jobs that the Hub did not read can be the ones.
        let partly = Ran {
            ended: false,
            ..one
        };
        assert_eq!(gone(&[partly, again.clone()]), NONE);
        let second = ran(3, 21, Some("c"), "success");
        assert_eq!(gone(&[again, second]), NONE, "the first attempt is missing");
    }

    /// Jobs that were skipped together have the same past. As many of them listed are all of them, and fewer can be any.
    #[test]
    fn jobs_with_the_same_past_go_together_or_by_their_name() {
        let skipped = |id, name| Ran {
            runner_id: None,
            started_at: Some("noon".into()),
            completed_at: Some("noon".into()),
            ..ran(1, id, name, "skipped")
        };
        let again = ran(2, 19, Some("z"), "success");
        let (one, other) = (skipped(1, None), skipped(2, None));
        let third = ran(1, 3, Some("y"), "success");
        let first = listed_again(&one, 2, 11, Some("a"));
        let second = listed_again(&one, 2, 12, Some("b"));
        let run = [one, other, third, again];
        let with = |more: &[Ran]| gone(&[&run[..], more].concat());
        assert_eq!(with(std::slice::from_ref(&first)), NONE);
        assert_eq!(
            with(&[first.clone(), second]),
            [1, 2, 3],
            "and then the third is the only one left"
        );
        let named = [skipped(1, Some("a")), skipped(2, Some("b")), first];
        assert_eq!(gone(&named), [1]);
    }
}
