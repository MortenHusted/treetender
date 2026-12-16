//! The stale lane list and its progress, as text and as JSON.
use crate::human_bytes;
use serde_json::{Value, json};
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};
use treetender::stale::{
    Choice, Lane, MergeProof, Offer, Outcome, Progress, Report, Standing, Survey,
};

const WAITING: &str = "waiting up to 5 minutes: another session holds the registry";

fn seconds_since(since: u64) -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    now.saturating_sub(since)
}

/// How long ago, in the largest unit that fits.
pub fn age(since: u64) -> String {
    let seconds = seconds_since(since);
    for (unit, length) in [("day", 86_400), ("hour", 3_600), ("minute", 60)] {
        match seconds / length {
            0 => {}
            1 => return format!("1 {unit} ago"),
            count => return format!("{count} {unit}s ago"),
        }
    }
    "just now".into()
}

pub fn label(standing: &Standing) -> &'static str {
    match standing {
        Standing::Ready { .. } => "ready",
        Standing::Recent => "recent",
        Standing::Unmerged => "unmerged",
        Standing::Kept { .. } => "kept",
    }
}

pub fn why(lane: &Lane) -> String {
    let used = lane
        .last_activity
        .map(|at| format!("last used {}", age(at)))
        .unwrap_or_default();
    let ignored = match lane.ignored.count() {
        0 => String::new(),
        1 => "; 1 ignored path".into(),
        count => format!("; {count} ignored paths"),
    };
    match &lane.standing {
        Standing::Ready { merged } => {
            let merged = match merged {
                MergeProof::Ancestor => "merged",
                MergeProof::SameTree => "merged, same content",
                MergeProof::SamePatches => "merged, same patches",
            };
            format!("{merged}; {used}{ignored}")
        }
        Standing::Recent => format!("merged; {used}{ignored}"),
        Standing::Unmerged => {
            let uncommitted = match lane.uncommitted {
                0 => String::new(),
                count => format!("{count} uncommitted; "),
            };
            let idle = match &lane.build_output {
                Some(output) => format!("idle build output {}; ", size(output.bytes)),
                None => String::new(),
            };
            format!("{idle}{uncommitted}{used}")
        }
        Standing::Kept { reasons } => reasons.join("; "),
    }
}

pub fn size(bytes: Option<u64>) -> String {
    bytes.map_or("unknown".into(), human_bytes)
}

/// `shown` is the survey, or the part of it that was asked for.
pub fn structured(survey: &Survey, shown: &Survey) -> serde_json::Result<Value> {
    let mut value = serde_json::to_value(shown)?;
    for (i, repository) in shown.repositories.iter().enumerate() {
        for (j, lane) in repository.lanes.iter().enumerate() {
            value["repositories"][i]["lanes"][j]["id"] = Choice { repository, lane }.id().into();
        }
    }
    let total = |wanted: fn(&Lane) -> bool| {
        let chosen: Vec<Choice> = survey.lanes().filter(|c| wanted(c.lane)).collect();
        json!({
            "lanes": chosen.len(),
            "bytes": chosen.iter().filter_map(Choice::bytes).sum::<u64>(),
        })
    };
    value["summary"] = json!({
        "surveyed_seconds_ago": seconds_since(survey.surveyed_at),
        "ready": total(|lane| matches!(lane.standing, Standing::Ready { .. })),
        "recent": total(|lane| matches!(lane.standing, Standing::Recent)),
        "idle_build_output": total(|lane| matches!(lane.offer(), Some(Offer::BuildOutput(_)))),
        "lanes_left_out": left_out(survey, shown),
    });
    value["fingerprint"] = survey.fingerprint().into();
    Ok(value)
}

fn left_out(survey: &Survey, shown: &Survey) -> usize {
    survey.lanes().count() - shown.lanes().count()
}

/// Prints `shown`, which is the survey or the part of it that was asked for.
pub fn print(survey: &Survey, shown: &Survey) {
    let ready: Vec<&Lane> = survey
        .repositories
        .iter()
        .flat_map(|repository| &repository.lanes)
        .filter(|lane| matches!(lane.standing, Standing::Ready { .. }))
        .collect();
    println!(
        "{} ready to remove, {} · surveyed {}",
        ready.len(),
        human_bytes(ready.iter().filter_map(|lane| lane.bytes).sum()),
        age(survey.surveyed_at)
    );
    for repository in &shown.repositories {
        println!(
            "\n{}  {}",
            repository.name,
            repository.primary_path.display()
        );
        if let Some(issue) = &repository.issue {
            println!("  {}", issue.message);
        }
        for lane in &repository.lanes {
            println!(
                "  {:<8}  {:>10}  {}  {}",
                label(&lane.standing),
                size(lane.bytes),
                lane.name,
                why(lane)
            );
        }
    }
    match left_out(survey, shown) {
        0 => {}
        1 => println!("\n1 lane that offers nothing is left out."),
        count => println!("\n{count} lanes that offer nothing are left out."),
    }
    if survey.repositories.is_empty() {
        println!("No enrolled repositories. Enroll one with `treetender --repo PATH enroll`.");
    }
    if !ready.is_empty() {
        println!(
            "\nRemove the ready lanes and keep their branches:\n  treetender stale --apply --expect-fingerprint {}\nLeave one out with --keep REPO/LANE.",
            survey.fingerprint()
        );
    }
    if survey
        .lanes()
        .any(|choice| matches!(choice.lane.offer(), Some(Offer::BuildOutput(_))))
    {
        println!(
            "\nClear the idle build output of an unmerged lane and keep its checkout:\n  treetender stale --apply --expect-fingerprint {} --only REPO/LANE",
            survey.fingerprint()
        );
    }
}

/// One JSON object on one line of stderr, where errors go too. Nobody reading
/// it is no reason to stop between two lanes.
pub fn print_structured_progress(progress: &Progress) {
    let mut line = match progress {
        Progress::Surveyed {
            repository,
            done,
            total,
        } => json!({
            "progress": "repository_surveyed",
            "repository": repository.name,
            "lanes": repository.lanes.len(),
            "done": done,
            "total": total,
        }),
        Progress::Started(choice) => json!({
            "progress": "lane_started",
            "lane": choice.id(),
            "surveyed_bytes": choice.bytes(),
        }),
        Progress::Waiting => json!({"progress": "waiting", "message": WAITING}),
        Progress::Finished(result) => {
            let mut line = json!(result);
            line["progress"] = "lane_finished".into();
            line
        }
    };
    line["version"] = 1.into();
    let _ = std::io::stderr().write_all(format!("{line}\n").as_bytes());
}

pub fn print_progress(progress: &Progress) {
    match progress {
        Progress::Surveyed { .. } => {}
        Progress::Started(choice) => {
            let what = match choice.lane.offer() {
                Some(Offer::BuildOutput(_)) => "Clearing build output of",
                _ => "Removing",
            };
            println!("{what} {} ({})", choice.id(), size(choice.bytes()));
        }
        Progress::Waiting => println!("  {WAITING}"),
        Progress::Finished(result) => match &result.outcome {
            Outcome::Removed { notes } => {
                println!("  removed");
                for note in notes {
                    println!("  {note}");
                }
            }
            Outcome::Reclaimed { notes } => {
                println!("  cleared; the checkout stays");
                for note in notes {
                    println!("  {note}");
                }
            }
            Outcome::Kept { reasons } => println!("  kept: {}", reasons.join("; ")),
            Outcome::Failed { error } => {
                println!("  FAILED: {}", error.message.replace('\n', "\n    "));
            }
        },
    }
}

pub fn print_report(report: &Report) {
    let count = |wanted: fn(&Outcome) -> bool| {
        report
            .lanes
            .iter()
            .filter(|result| wanted(&result.outcome))
            .count()
    };
    let cleared = match count(|o| matches!(o, Outcome::Reclaimed { .. })) {
        0 => String::new(),
        cleared => format!("{cleared} cleared, "),
    };
    println!(
        "{} removed, {cleared}{} kept, {} failed · gained {} by surveyed size",
        count(|o| matches!(o, Outcome::Removed { .. })),
        count(|o| matches!(o, Outcome::Kept { .. })),
        count(|o| matches!(o, Outcome::Failed { .. })),
        human_bytes(report.gained_surveyed_bytes)
    );
}
