//! The stale lane list as text.
use crate::human_bytes;
use std::time::{SystemTime, UNIX_EPOCH};
use treetender::stale::{Lane, MergeProof, Offer, Outcome, Progress, Report, Standing, Survey};

/// How long ago, in the largest unit that fits.
pub fn age(since: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let seconds = now.saturating_sub(since);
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

pub fn print(survey: &Survey) {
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
    for repository in &survey.repositories {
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

pub fn print_progress(progress: &Progress) {
    match progress {
        Progress::Started(choice) => {
            let what = match choice.lane.offer() {
                Some(Offer::BuildOutput(_)) => "Clearing build output of",
                _ => "Removing",
            };
            println!("{what} {} ({})", choice.id(), size(choice.bytes()));
        }
        Progress::Waiting => print_waiting(),
        Progress::Finished(result) => match &result.outcome {
            Outcome::Removed { notes } => {
                println!("  removed");
                for note in notes {
                    println!("  {note}");
                }
            }
            Outcome::Reclaimed => println!("  cleared; the checkout stays"),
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
    let cleared = match count(|o| matches!(o, Outcome::Reclaimed)) {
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

pub fn print_waiting() {
    println!("  waiting up to 5 minutes: another session holds the registry");
}
