use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Result, anyhow};

use super::{Message, Timer, Watch, Watched, apart, speaking_for};
use crate::cleanup::{Event, Job};
use crate::path::RelPath;
use crate::remove;

#[cfg(unix)]
pub(super) fn signals(sender: std::sync::mpsc::Sender<Message>) -> Result<()> {
    use signal_hook::consts::{SIGUSR1, SIGUSR2};
    let mut signals = signal_hook::iterator::Signals::new([SIGUSR1, SIGUSR2])?;
    std::thread::spawn(move || {
        for signal in signals.forever() {
            let name = if signal == SIGUSR1 { "signal:usr1" } else { "signal:usr2" };
            if sender.send(Message::Signal(Event::Signal(name.to_owned()))).is_err() {
                break;
            }
        }
    });
    Ok(())
}

struct Alarm {
    event: Event,
    timer: Option<Timer>,
    /// Presence fires once on entry, even if the file is then written many times.
    matched: bool,
    /// A completed idle period stays consumed until the next edit.
    last_idle: Option<SystemTime>,
}

struct Task {
    job: Job,
    alarms: Vec<Alarm>,
}

#[derive(Default)]
pub(super) struct Schedule {
    tasks: BTreeMap<String, Task>,
    pub(super) running: Option<String>,
}

impl Alarm {
    fn check(&mut self, root: &Path, now: SystemTime, wait: Duration) -> Result<()> {
        let (Event::Present(path) | Event::Absent(path)) = &self.event else { return Ok(()) };
        let matched = path.join_to(root).try_exists()? == matches!(self.event, Event::Present(_));
        if self.matched != matched {
            self.timer = matched.then_some(Timer { since: now, wait });
            self.matched = matched;
        }
        Ok(())
    }

    fn new(job: &Job, event: &Event, root: &Path, now: SystemTime) -> Result<Self> {
        let wait = match event {
            Event::Startup => Some(Duration::ZERO),
            Event::Interval(wait) => Some(*wait),
            _ => None,
        };
        let mut alarm = Self {
            event: event.clone(),
            timer: wait.map(|wait| Timer { since: now, wait }),
            matched: false,
            last_idle: None,
        };
        alarm.rescan(job, root, now)?;
        Ok(alarm)
    }

    fn rescan(&mut self, job: &Job, root: &Path, now: SystemTime) -> Result<()> {
        if self.event == Event::Idle
            && let Some((path, idle)) = job.idle()
        {
            self.timer = remove::modified(root, path)?
                .filter(|stamp| self.last_idle.is_none_or(|last| *stamp > last))
                .map(|modified| {
                    let wait = now
                        .duration_since(modified)
                        .map_or_else(|later| idle.saturating_add(later.duration()), |age| idle.saturating_sub(age));
                    Timer { since: now, wait }
                });
        } else {
            self.check(root, now, Duration::ZERO)?;
        }
        Ok(())
    }
}

impl Schedule {
    pub(super) fn load(&mut self, jobs: &BTreeMap<String, Job>, root: &Path, now: SystemTime) -> Result<()> {
        self.tasks.retain(|name, task| jobs.get(name) == Some(&task.job));
        let mut errors = Vec::new();
        for (name, job) in jobs {
            if job.on.is_empty() || self.tasks.contains_key(name) {
                continue;
            }
            let alarms = job.on.iter().map(|event| Alarm::new(job, event, root, now)).collect::<Result<_>>();
            match alarms {
                Ok(alarms) => {
                    self.tasks.insert(name.clone(), Task { job: job.clone(), alarms });
                }
                Err(error) => errors.push(format!("{name}: {error:#}")),
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(anyhow!(errors.join("\n"))) }
    }

    pub(super) fn fire(&mut self, event: &Event, now: SystemTime) {
        for alarm in self.tasks.values_mut().flat_map(|task| &mut task.alarms) {
            if alarm.event == *event {
                alarm.timer = Some(Timer { since: now, wait: Duration::ZERO });
            }
        }
    }

    /// Recover filesystem conditions without replaying startup or moving interval deadlines.
    pub(super) fn rescan(&mut self, root: &Path, now: SystemTime) -> Result<()> {
        let mut errors = Vec::new();
        for (name, task) in &mut self.tasks {
            for alarm in &mut task.alarms {
                if let Err(error) = alarm.rescan(&task.job, root, now) {
                    errors.push(format!("{name}: {error:#}"));
                }
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(anyhow!(errors.join("\n"))) }
    }

    pub(super) fn see(&mut self, root: &Path, name: &RelPath, now: SystemTime, wait: Duration) -> Result<()> {
        let touches = |path: &RelPath| path == name || name.is_below(path) || path.is_below(name);
        for task in self.tasks.values_mut() {
            for alarm in &mut task.alarms {
                match &alarm.event {
                    Event::Change(path) if touches(path) => alarm.timer = Some(Timer { since: now, wait }),
                    Event::Present(path) | Event::Absent(path) if path == name || path.is_below(name) => {
                        alarm.check(root, now, wait)?;
                    }
                    Event::Idle
                        if let Some((path, idle)) = task.job.idle()
                            && touches(path) =>
                    {
                        alarm.timer = Some(Timer { since: now, wait: idle });
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// At most one cleanup per project at once. Coalesce simultaneous triggers of the same job.
    fn next(&mut self, now: SystemTime) -> (Option<Duration>, Option<(String, Event)>) {
        if self.running.is_some() {
            return (None, None);
        }
        // A busy source that fires during its own job must not starve the other jobs.
        let armed = self.tasks.iter_mut().filter_map(|(name, task)| {
            let next =
                task.alarms.iter().filter_map(|alarm| alarm.timer).map(|timer| (timer.left(now), timer.since)).min()?;
            Some((next, name, task))
        });
        let Some(((wait, _), name, task)) = armed.min_by_key(|(key, ..)| *key) else { return (None, None) };
        if !wait.is_zero() {
            return (Some(wait), None);
        }
        let mut fired = None;
        for alarm in &mut task.alarms {
            if alarm.timer.take_if(|timer| timer.is_over(now)).is_some() {
                if alarm.event == Event::Idle {
                    alarm.last_idle = Some(now);
                }
                fired.get_or_insert_with(|| (name.clone(), alarm.event.clone()));
            }
        }
        self.running = Some(name.clone());
        (None, fired)
    }
}

impl Watched {
    pub(super) fn clean_due(&mut self, watch: &Watch, now: SystemTime) -> Option<Duration> {
        let (left, due) = self.cleanup.next(now);
        let Some((name, event)) = due else { return left };
        let (sender, children) = (watch.sender.clone(), watch.children.clone());
        let (root, set) = (self.project.root.clone(), watch.cli.set.clone());
        std::thread::spawn(move || {
            let result = speaking_for(&root, || {
                let args = ["clean", "--on", &event.to_string(), "--", &name];
                apart(&children, &root, &set, |command| {
                    command.args(args);
                })
            });
            let _ = sender.send(Message::Cleaned(root, result));
        });
        None
    }

    pub(super) fn cleaned(&mut self, result: Result<Vec<String>>) {
        // Count intervals from completion so a slow first job cannot starve the rest.
        if let Some(name) = self.cleanup.running.take()
            && let Some(task) = self.cleanup.tasks.get_mut(&name)
        {
            for alarm in &mut task.alarms {
                if let Event::Interval(wait) = alarm.event
                    && alarm.timer.is_none()
                {
                    alarm.timer = Some(Timer { since: SystemTime::now(), wait });
                }
            }
        }
        self.wake.wait = Duration::ZERO;
        match result {
            Ok(lines) => speaking_for(&self.project.root, || lines.iter().for_each(|line| eprintln!("{line}"))),
            Err(error) => self.complain(&error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idle_command_fires_once_per_edit_across_rescans() {
        let root = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(root.path().join("input")).unwrap();
        let jobs =
            serde_json::from_str(r#"{"work":{"on":["idle"],"watch":"input","idle":"1h","run":["command"]}}"#).unwrap();
        let now = SystemTime::now();
        file.set_modified(now - Duration::from_hours(2)).unwrap();
        let mut schedule = Schedule::default();
        schedule.load(&jobs, root.path(), now).unwrap();
        assert!(schedule.next(now).1.is_some());
        schedule.running = None;
        let later = now + Duration::from_hours(3);
        schedule.rescan(root.path(), later).unwrap();
        assert_eq!(schedule.next(later), (None, None));
        file.set_modified(now + Duration::from_hours(1)).unwrap();
        schedule.rescan(root.path(), later).unwrap();
        assert!(schedule.next(later).1.is_some());
    }

    #[test]
    fn a_rescan_recovers_a_missed_file_without_restarting_the_daily_job() {
        let root = tempfile::tempdir().unwrap();
        let jobs = serde_json::from_str(
            r#"{"daily":{"on":["startup","1d"],"remove":"old"},"ready":{"on":["present:go"],"remove":"work"}}"#,
        )
        .unwrap();
        let start = SystemTime::now();
        let mut schedule = Schedule::default();
        schedule.load(&jobs, root.path(), start).unwrap();
        assert_eq!(schedule.next(start).1, Some(("daily".to_owned(), Event::Startup)));
        schedule.running = None;
        std::fs::write(root.path().join("go"), "").unwrap();
        let now = start + Duration::from_hours(1);
        schedule.rescan(root.path(), now).unwrap();
        schedule.load(&jobs, root.path(), now).unwrap();
        assert_eq!(schedule.next(now).1.unwrap().0, "ready");
        schedule.running = None;
        assert_eq!(schedule.next(now), (Some(Duration::from_hours(23)), None));
    }
}
