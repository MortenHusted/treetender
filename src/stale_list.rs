//! The stale lane list as text.
use crate::human_bytes;
use std::time::{SystemTime, UNIX_EPOCH};
use treetender::stale::{Lane, MergeProof, Standing, Survey};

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
    match &lane.standing {
        Standing::Ready { merged } => {
            let merged = match merged {
                MergeProof::Ancestor => "merged",
                MergeProof::SameTree => "merged, same content",
                MergeProof::SamePatches => "merged, same patches",
            };
            format!("{merged}; {used}")
        }
        Standing::Recent => format!("merged; {used}"),
        Standing::Unmerged => match lane.uncommitted {
            0 => used,
            count => format!("{count} uncommitted; {used}"),
        },
        Standing::Kept { reasons } => reasons.join("; "),
    }
}

pub fn size(lane: &Lane) -> String {
    lane.bytes.map_or("unknown".into(), human_bytes)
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
                size(lane),
                lane.name,
                why(lane)
            );
        }
    }
    if survey.repositories.is_empty() {
        println!("No enrolled repositories. Enroll one with `treetender --repo PATH enroll`.");
    }
}

pub fn print_waiting() {
    println!("  waiting up to 5 minutes: another session holds the registry");
}
