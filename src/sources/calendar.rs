use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender, TryRecvError},
};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{
    AppConfig, CalendarAgenda, CalendarAgendaEvent, CalendarEvent, SourceHealth, SourceId,
    StateUpdate, SystemUpdate,
};

use super::{current_epoch_seconds, sleep_with_cancellation};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CalendarMonthRequest {
    pub year: i32,
    pub month: u32,
}

impl CalendarMonthRequest {
    pub fn new(year: i32, month: u32) -> Result<Self> {
        if !(1..=12).contains(&month) {
            bail!("calendar month must be between 1 and 12");
        }
        Ok(Self { year, month })
    }

    fn range(self) -> (String, String) {
        let (next_year, next_month) = if self.month == 12 {
            (self.year + 1, 1)
        } else {
            (self.year, self.month + 1)
        };
        (
            format!("{:04}-{:02}-01", self.year, self.month),
            format!("{next_year:04}-{next_month:02}-01"),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarRecord {
    pub healthy: bool,
    pub id: String,
    pub title: String,
    pub location: Option<String>,
    pub start_epoch: i64,
    pub end_epoch: i64,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CalendarPayload {
    #[serde(default)]
    fetched_at: Option<i64>,
    healthy: bool,
    #[serde(default)]
    empty: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct CalendarAgendaPayload {
    #[serde(default)]
    fetched_at: Option<i64>,
    healthy: bool,
    #[serde(default)]
    error: Option<String>,
    range_start: String,
    range_end: String,
    #[serde(default)]
    events: Vec<CalendarAgendaEvent>,
}

pub fn parse_calendar_json(text: &str) -> Result<CalendarRecord> {
    let record: CalendarRecord =
        serde_json::from_str(text).context("failed to parse calendar JSON")?;
    if record.start_epoch <= 0 {
        bail!("start_epoch must be positive");
    }
    if record.end_epoch <= 0 {
        bail!("end_epoch must be positive");
    }
    if record.end_epoch < record.start_epoch {
        bail!("end_epoch must be greater than or equal to start_epoch");
    }

    Ok(record)
}

struct CalendarSource {
    script: PathBuf,
    refresh: Duration,
    retry: Duration,
}

struct Sample {
    result: Result<SystemUpdate, String>,
    fetched_at: i64,
    cached: bool,
    received: Instant,
    refresh_after: Duration,
}

impl Sample {
    fn remaining(&self) -> Duration {
        self.refresh_after.saturating_sub(self.received.elapsed())
    }

    fn publish(&self, sender: &Sender<StateUpdate>, source: SourceId, replay: bool) -> bool {
        let health = match &self.result {
            Ok(value) => {
                let update = if replay || self.cached {
                    StateUpdate::CachedSystem {
                        value: value.clone(),
                        fetched_at: self.fetched_at,
                    }
                } else {
                    StateUpdate::System(value.clone())
                };
                if sender.send(update).is_err() {
                    return false;
                }
                SourceHealth::Healthy
            }
            Err(message) => SourceHealth::Disconnected {
                message: message.clone(),
            },
        };
        sender.send(StateUpdate::Health { source, health }).is_ok()
    }
}

impl CalendarSource {
    fn new(script: PathBuf, config: &AppConfig) -> Self {
        // Leave headroom for the backend before the last good sample expires.
        let freshness = config.freshness.calendar_seconds;
        let refresh = freshness
            .saturating_sub((freshness / 5).min(5))
            .clamp(1, 120);
        Self {
            script,
            refresh: Duration::from_secs(refresh),
            retry: Duration::from_secs(config.retry_backoff.calendar_seconds.max(1)),
        }
    }

    fn fetch(
        &self,
        month: Option<CalendarMonthRequest>,
        cancelled: impl FnMut() -> bool,
    ) -> Sample {
        let result = self.read(month, cancelled);
        let now = current_epoch_seconds();
        let (result, fetched_at, refresh_after) = match result {
            Ok((value, fetched_at)) => {
                let fetched_at = fetched_at.unwrap_or(now).min(now);
                let age = Duration::from_secs(now.abs_diff(fetched_at));
                let mut delay = self.refresh.saturating_sub(age).max(Duration::from_secs(1));
                if let SystemUpdate::Calendar(Some(event)) = &value {
                    // Pick up a following event as soon as the current one ends.
                    let end = event
                        .end_epoch
                        .unwrap_or_default()
                        .max(event.start_epoch.saturating_add(1));
                    if end > now {
                        delay = delay.min(Duration::from_secs(now.abs_diff(end)));
                    }
                }
                (Ok(value), fetched_at, delay)
            }
            Err(error) => (Err(format!("{error:#}")), now, self.retry),
        };
        Sample {
            result,
            fetched_at,
            cached: fetched_at < now,
            received: Instant::now(),
            refresh_after,
        }
    }

    fn read(
        &self,
        month: Option<CalendarMonthRequest>,
        cancelled: impl FnMut() -> bool,
    ) -> Result<(SystemUpdate, Option<i64>)> {
        let mut command = Command::new(&self.script);
        command.env(
            "NEXT_EVENT_CACHE_TTL_SECS",
            self.refresh.as_secs().to_string(),
        );
        if let Some(month) = month {
            let (start, end) = month.range();
            command.args(["--agenda-json", "--from", &start, "--to", &end]);
        } else {
            command.arg("--json");
        }
        let output =
            crate::process::output_until(&mut command, crate::process::COMMAND_TIMEOUT, cancelled)
                .with_context(|| format!("failed to execute {}", self.script.display()))?;
        if !output.status.success() {
            bail!(
                "calendar script failed with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let text = std::str::from_utf8(&output.stdout).context("calendar output was not UTF-8")?;
        if let Some(month) = month {
            let (agenda, fetched_at) = parse_agenda(text, month)?;
            return Ok((SystemUpdate::CalendarAgenda(Some(agenda)), fetched_at));
        }

        let payload: CalendarPayload =
            serde_json::from_str(text).context("failed to parse calendar source payload")?;
        if !payload.healthy {
            bail!(
                "{}",
                payload
                    .error
                    .filter(|message| !message.trim().is_empty())
                    .unwrap_or_else(|| "calendar source reported an unhealthy backend".to_string())
            );
        }
        let event = if payload.empty {
            None
        } else {
            let record = parse_calendar_json(text)?;
            Some(CalendarEvent {
                id: record.id,
                title: record.title,
                location: record.location,
                start_epoch: record.start_epoch,
                end_epoch: Some(record.end_epoch),
                changed_at: 0,
            })
        };
        Ok((SystemUpdate::Calendar(event), payload.fetched_at))
    }
}

pub fn spawn_calendar_source(
    script_path: PathBuf,
    sender: Sender<StateUpdate>,
    cancelled: Arc<AtomicBool>,
    config: &AppConfig,
) -> thread::JoinHandle<()> {
    let source = CalendarSource::new(script_path, config);
    thread::spawn(move || {
        while !cancelled.load(Ordering::Relaxed) {
            let sample = source.fetch(None, || cancelled.load(Ordering::Relaxed));
            if cancelled.load(Ordering::Relaxed)
                || !sample.publish(&sender, SourceId::Calendar, false)
                || !sleep_with_cancellation(sample.remaining(), &cancelled)
            {
                break;
            }
        }
    })
}

/// A mapped calendar sends its selected month. None suspends all monthly work.
pub fn spawn_calendar_agenda_source(
    script_path: PathBuf,
    sender: Sender<StateUpdate>,
    cancelled: Arc<AtomicBool>,
    config: &AppConfig,
) -> (Sender<Option<CalendarMonthRequest>>, thread::JoinHandle<()>) {
    let (request_sender, requests) = mpsc::channel();
    let mut source = CalendarSource::new(script_path, config);
    // Let an open month refresh just before the next-event cache. Otherwise
    // both requests could launch the same backend as their shared data expires.
    source.refresh -= Duration::from_secs((source.refresh.as_secs() / 10).min(5));
    let handle = thread::spawn(move || {
        let mut active = None;
        let mut months: HashMap<CalendarMonthRequest, Sample> = HashMap::new();
        let mut changed = false;
        while !cancelled.load(Ordering::Relaxed) {
            if !changed {
                let delay = active
                    .and_then(|month| months.get(&month))
                    .map_or(Duration::MAX, Sample::remaining);
                match requests.recv_timeout(delay.min(Duration::from_millis(500))) {
                    Ok(request) => {
                        let request = requests.try_iter().last().unwrap_or(request);
                        changed = active != request;
                        active = request;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }

            let Some(request) = active else {
                changed = false;
                continue;
            };
            months.retain(|_, sample| !sample.remaining().is_zero());
            if let Some(sample) = months.get(&request) {
                if changed && !sample.publish(&sender, SourceId::CalendarAgenda, true) {
                    break;
                }
                changed = false;
                continue;
            }

            // Changing the selected month or hiding the panel cancels the entire
            // helper process group. Never publish an obsolete reply as an error.
            let mut closed = false;
            let mut interrupted = false;
            let sample = source.fetch(Some(request), || {
                closed =
                    cancelled.load(Ordering::Relaxed) || !drain_requests(&requests, &mut active);
                interrupted = active != Some(request);
                closed || interrupted
            });
            if closed
                || cancelled.load(Ordering::Relaxed)
                || !drain_requests(&requests, &mut active)
            {
                break;
            }
            changed = interrupted || active != Some(request);
            if changed {
                continue;
            }
            if !sample.publish(&sender, SourceId::CalendarAgenda, false) {
                break;
            }
            if months.len() >= 4
                && let Some(oldest) = months
                    .iter()
                    .min_by_key(|(_, value)| value.received)
                    .map(|(key, _)| *key)
            {
                months.remove(&oldest);
            }
            months.insert(request, sample);
        }
    });
    (request_sender, handle)
}

fn drain_requests(
    requests: &Receiver<Option<CalendarMonthRequest>>,
    active: &mut Option<CalendarMonthRequest>,
) -> bool {
    loop {
        match requests.try_recv() {
            Ok(request) => *active = request,
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Disconnected) => return false,
        }
    }
}

pub fn parse_calendar_agenda_json(
    text: &str,
    request: CalendarMonthRequest,
) -> Result<CalendarAgenda> {
    parse_agenda(text, request).map(|(agenda, _)| agenda)
}

fn parse_agenda(
    text: &str,
    request: CalendarMonthRequest,
) -> Result<(CalendarAgenda, Option<i64>)> {
    let (range_start, range_end) = request.range();
    let mut payload: CalendarAgendaPayload =
        serde_json::from_str(text).context("failed to parse calendar agenda JSON")?;
    if !payload.healthy {
        bail!(
            "{}",
            payload
                .error
                .filter(|message| !message.trim().is_empty())
                .unwrap_or_else(|| "calendar agenda backend is unavailable".to_string())
        );
    }
    if payload.range_start != range_start || payload.range_end != range_end {
        bail!("calendar agenda response range does not match request");
    }
    validate_agenda_events(&payload.events)?;
    payload.events.sort_by(|left, right| {
        (left.start_epoch, &left.title, &left.id).cmp(&(right.start_epoch, &right.title, &right.id))
    });
    // An ID can represent an entire recurring series.
    let mut seen = std::collections::HashSet::new();
    payload
        .events
        .retain(|event| seen.insert((event.start_epoch, event.id.clone())));
    Ok((
        CalendarAgenda {
            year: request.year,
            month: request.month,
            events: payload.events,
        },
        payload.fetched_at,
    ))
}

fn validate_agenda_events(events: &[CalendarAgendaEvent]) -> Result<()> {
    for event in events {
        if event.id.trim().is_empty() {
            bail!("calendar agenda event id must not be empty");
        }
        if event.title.trim().is_empty() {
            bail!("calendar agenda event title must not be empty");
        }
        if event.start_epoch <= 0 || event.end_epoch <= 0 {
            bail!("calendar agenda event timestamps must be positive");
        }
        if event.end_epoch < event.start_epoch {
            bail!("calendar agenda event end must not precede start");
        }
    }
    Ok(())
}
