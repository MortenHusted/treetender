use crate::{
    human_bytes,
    stale_list::{age, label, size, why},
};
use anyhow::{Result, bail};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, IsTerminal, Stdout},
    path::PathBuf,
    time::Duration,
};
use treetender::{
    Engine, Operation, Plan, Selectors, Workspace,
    stale::{Choice, Offer, Standing, Survey},
};

struct ResourceRow {
    resource_id: String,
    state: String,
}

struct TerminalGuard;
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
    }
}

struct App {
    workspace: String,
    workspaces: Vec<Workspace>,
    resources: Vec<ResourceRow>,
    cursor: usize,
    retained: BTreeSet<String>,
    plan: Option<Plan>,
    detail: String,
    message: String,
    scroll: u16,
}

impl App {
    fn new(workspace: String) -> Self {
        Self {
            workspace,
            workspaces: vec![],
            resources: vec![],
            cursor: 0,
            retained: BTreeSet::new(),
            plan: None,
            detail: String::new(),
            message: "Read-only until you register or apply a reviewed plan.".into(),
            scroll: 0,
        }
    }

    fn refresh(&mut self, engine: &Engine) -> Result<()> {
        self.workspaces = engine.list()?;
        match engine.status(&self.workspace) {
            Ok(status) => {
                self.workspace = status.workspace.id.clone();
                self.resources = status
                    .resources
                    .iter()
                    .map(|r| ResourceRow {
                        resource_id: r.resource_id.clone(),
                        state: r.state.clone(),
                    })
                    .collect();
                for resource in &status.declarations.resources {
                    if let Some(row) = self
                        .resources
                        .iter_mut()
                        .find(|r| r.resource_id == resource.id)
                    {
                        if resource.is_passive() {
                            row.state = format!("passive; retained {} receipt", row.state);
                        }
                    } else {
                        self.resources.push(ResourceRow {
                            resource_id: resource.id.clone(),
                            state: if resource.is_passive() {
                                "passive · declared only".into()
                            } else {
                                format!("{:?} declaration", resource.ownership)
                            },
                        });
                    }
                }
                self.detail = serde_json::to_string_pretty(&status)?;
            }
            Err(error) => {
                self.resources.clear();
                self.detail = error.to_string();
            }
        }
        self.cursor = self.cursor.min(self.resources.len().saturating_sub(1));
        self.scroll = 0;
        Ok(())
    }

    fn toggle_retain(&mut self) {
        if let Some(resource) = self.resources.get(self.cursor) {
            if !self.retained.remove(&resource.resource_id) {
                self.retained.insert(resource.resource_id.clone());
            }
            self.plan = None;
            self.message =
                "Retention selection changed; generate a new plan before applying.".into();
        }
    }

    fn select_workspace(&mut self, direction: isize, engine: &Engine) -> Result<()> {
        if self.workspaces.is_empty() {
            return Ok(());
        }
        let current = self
            .workspaces
            .iter()
            .position(|w| w.id == self.workspace || w.path.to_string_lossy() == self.workspace)
            .unwrap_or(0);
        let index =
            (current as isize + direction).rem_euclid(self.workspaces.len() as isize) as usize;
        self.workspace = self.workspaces[index].id.clone();
        self.plan = None;
        self.retained.clear();
        self.cursor = 0;
        self.refresh(engine)
    }

    fn make_plan(&mut self, operation: Operation, engine: &Engine) -> Result<()> {
        let only = if matches!(operation, Operation::Forget | Operation::Adopt) {
            self.resources
                .get(self.cursor)
                .map(|r| vec![r.resource_id.clone()])
                .unwrap_or_default()
        } else {
            vec![]
        };
        let retain = if operation == Operation::Unregister {
            vec![]
        } else {
            self.retained.iter().cloned().collect()
        };
        let plan = engine.plan(&self.workspace, operation, Selectors { only, retain })?;
        self.detail = serde_json::to_string_pretty(&plan)?;
        self.message = if plan.blockers.is_empty() {
            format!(
                "Review {:?}: {} steps, {} exclusions. Press a to apply this exact plan.",
                plan.operation,
                plan.steps.len(),
                plan.exclusions.len()
            )
        } else {
            format!(
                "Blocked: {}. No operation will be applied.",
                plan.blockers.join("; ")
            )
        };
        self.scroll = 0;
        self.plan = Some(plan);
        Ok(())
    }

    fn apply(&mut self, engine: &Engine) -> Result<()> {
        let Some(plan) = self.plan.take() else {
            self.message = "Choose an operation and review its plan before applying.".into();
            return Ok(());
        };
        if !plan.blockers.is_empty() {
            self.message = "The plan has blockers. Resolve them and generate a new plan.".into();
            self.plan = Some(plan);
            return Ok(());
        }
        let result = engine.apply(&plan)?;
        self.refresh(engine)?;
        self.detail = serde_json::to_string_pretty(&result)?;
        self.message = if result.success {
            "Applied. Completed receipts are recorded.".into()
        } else {
            "Operation failed; completed receipts are retained. Review recovery details.".into()
        };
        Ok(())
    }
}

pub fn interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// Takes over the terminal until the guard is dropped.
fn open() -> Result<(TerminalGuard, Terminal<CrosstermBackend<Stdout>>)> {
    enable_raw_mode()?;
    let guard = TerminalGuard;
    execute!(io::stdout(), EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    terminal.clear()?;
    Ok((guard, terminal))
}

fn next_key() -> Result<Option<KeyEvent>> {
    if !event::poll(Duration::from_millis(200))? {
        return Ok(None);
    }
    Ok(match event::read()? {
        Event::Key(key) if key.kind == KeyEventKind::Press => Some(key),
        _ => None,
    })
}

pub fn run(engine: Engine, workspace: String) -> Result<()> {
    if !interactive() {
        bail!("TUI requires an interactive terminal; use --json status/plan/apply for automation");
    }
    let mut app = App::new(workspace);
    app.refresh(&engine)?;
    let (_guard, mut terminal) = open()?;
    loop {
        terminal.draw(|frame| draw(frame, &app))?;
        let Some(key) = next_key()? else {
            continue;
        };
        let operation = match key.code {
            KeyCode::Char('1') => Some(Operation::Prepare),
            KeyCode::Char('2') => Some(Operation::Build),
            KeyCode::Char('3') => Some(Operation::Check),
            KeyCode::Char('4') => Some(Operation::Start),
            KeyCode::Char('5') => Some(Operation::Stop),
            KeyCode::Char('6') => Some(Operation::Clean),
            KeyCode::Char('7') => Some(Operation::Forget),
            KeyCode::Char('8') => Some(Operation::Adopt),
            KeyCode::Char('9') => Some(Operation::Unregister),
            _ => None,
        };
        let result = if let Some(operation) = operation {
            app.make_plan(operation, &engine)
        } else {
            match key.code {
                KeyCode::Char('q') => break,
                KeyCode::Char('a') => app.apply(&engine),
                KeyCode::Char('r') => engine
                    .register(
                        &app.workspaces
                            .iter()
                            .find(|w| w.id == app.workspace)
                            .map(|w| w.path.clone())
                            .unwrap_or_else(|| std::path::PathBuf::from(&app.workspace)),
                    )
                    .map_err(anyhow::Error::from)
                    .and_then(|_| app.refresh(&engine)),
                KeyCode::Char('g') => {
                    app.plan = None;
                    app.refresh(&engine)
                }
                KeyCode::Char('[') => app.select_workspace(-1, &engine),
                KeyCode::Char(']') => app.select_workspace(1, &engine),
                KeyCode::Down | KeyCode::Char('j') => {
                    app.cursor = (app.cursor + 1).min(app.resources.len().saturating_sub(1));
                    Ok(())
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    app.cursor = app.cursor.saturating_sub(1);
                    Ok(())
                }
                KeyCode::Char(' ') => {
                    app.toggle_retain();
                    Ok(())
                }
                KeyCode::PageDown => {
                    app.scroll = app.scroll.saturating_add(10);
                    Ok(())
                }
                KeyCode::PageUp => {
                    app.scroll = app.scroll.saturating_sub(10);
                    Ok(())
                }
                KeyCode::Esc => {
                    app.plan = None;
                    app.refresh(&engine)
                }
                _ => Ok(()),
            }
        };
        if let Err(error) = result {
            app.message = format!("{error:#}");
        }
    }
    Ok(())
}

enum Row<'a> {
    Repository {
        name: &'a str,
        issue: Option<&'a str>,
    },
    Lane {
        choice: Choice<'a>,
        ticked: bool,
    },
}

#[derive(PartialEq)]
enum Step {
    Choosing,
    Reviewing,
    Confirmed,
    Cancelled,
}

/// The stale lane list while someone decides. It removes nothing itself.
struct Checklist<'a> {
    surveyed_at: u64,
    rows: Vec<Row<'a>>,
    cursor: usize,
    /// The line the review is scrolled to.
    reviewed: usize,
    /// Removal commands by common directory, for the review.
    commands: BTreeMap<PathBuf, String>,
    step: Step,
    message: String,
}

impl<'a> Checklist<'a> {
    fn new(survey: &'a Survey, commands: BTreeMap<PathBuf, String>) -> Self {
        let mut rows = Vec::new();
        for repository in &survey.repositories {
            rows.push(Row::Repository {
                name: &repository.name,
                issue: repository.issue.as_ref().map(|e| e.message.as_str()),
            });
            rows.extend(repository.lanes.iter().map(|lane| Row::Lane {
                choice: Choice { repository, lane },
                ticked: matches!(lane.standing, Standing::Ready { .. }),
            }));
        }
        let cursor = rows
            .iter()
            .position(|row| matches!(row, Row::Lane { .. }))
            .unwrap_or(0);
        Self {
            surveyed_at: survey.surveyed_at,
            rows,
            cursor,
            reviewed: 0,
            commands,
            step: Step::Choosing,
            message: String::new(),
        }
    }

    fn chosen(&self) -> Vec<Choice<'a>> {
        self.rows
            .iter()
            .filter_map(|row| match row {
                Row::Lane {
                    choice,
                    ticked: true,
                } => Some(*choice),
                _ => None,
            })
            .collect()
    }

    fn total(&self) -> String {
        let chosen = self.chosen();
        format!(
            "{} ticked, {}",
            chosen.len(),
            human_bytes(chosen.iter().filter_map(Choice::bytes).sum())
        )
    }

    fn select(&mut self, mut candidates: impl Iterator<Item = usize>) {
        if let Some(row) = candidates.find(|&i| matches!(self.rows[i], Row::Lane { .. })) {
            self.cursor = row;
        }
    }

    fn toggle(&mut self) {
        if let Some(Row::Lane { choice, ticked }) = self.rows.get_mut(self.cursor) {
            if choice.lane.offer().is_some() {
                *ticked = !*ticked;
            } else {
                self.message = format!("{} stays: {}", choice.lane.name, choice.lane.refusal());
            }
        }
    }

    fn press(&mut self, key: KeyEvent) {
        self.message.clear();
        let interrupted =
            key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        match (&self.step, key.code) {
            (_, KeyCode::Char('q')) => self.step = Step::Cancelled,
            _ if interrupted => self.step = Step::Cancelled,
            (Step::Choosing, KeyCode::Down | KeyCode::Char('j')) => {
                self.select(self.cursor + 1..self.rows.len());
            }
            (Step::Choosing, KeyCode::Up | KeyCode::Char('k')) => {
                self.select((0..self.cursor).rev());
            }
            (Step::Choosing, KeyCode::Char(' ')) => self.toggle(),
            (Step::Choosing, KeyCode::Enter) => {
                if self.chosen().is_empty() {
                    self.message = "Nothing is ticked.".into();
                } else {
                    self.reviewed = 0;
                    self.step = Step::Reviewing;
                }
            }
            (Step::Reviewing, KeyCode::Down | KeyCode::Char('j')) => {
                self.reviewed = (self.reviewed + 1).min(self.review().len() - 1);
            }
            (Step::Reviewing, KeyCode::Up | KeyCode::Char('k')) => {
                self.reviewed = self.reviewed.saturating_sub(1);
            }
            (Step::Reviewing, KeyCode::Char('y')) => self.step = Step::Confirmed,
            (Step::Reviewing, KeyCode::Esc | KeyCode::Char('n')) => self.step = Step::Choosing,
            _ => {}
        }
    }

    fn list(&self) -> Vec<ListItem<'a>> {
        self.rows
            .iter()
            .map(|row| match row {
                Row::Repository { name, issue } => ListItem::new(match issue {
                    Some(issue) => format!("{name} · {issue}"),
                    None => (*name).to_owned(),
                })
                .style(Style::default().add_modifier(Modifier::BOLD)),
                Row::Lane { choice, ticked } => {
                    let lane = choice.lane;
                    let mark = match (lane.offer().is_some(), ticked) {
                        (false, _) => "   ",
                        (true, false) => "[ ]",
                        (true, true) => "[x]",
                    };
                    let style = match lane.standing {
                        Standing::Kept { .. } => Style::default().add_modifier(Modifier::DIM),
                        _ => Style::default(),
                    };
                    ListItem::new(format!(
                        "{mark} {:<8} {:>10}  {}  {}",
                        label(&lane.standing),
                        size(lane.bytes),
                        lane.name,
                        why(lane)
                    ))
                    .style(style)
                }
            })
            .collect()
    }

    /// One line for each ticked lane, then one for each ignored path that goes
    /// with it, so that a long list scrolls line by line.
    fn review(&self) -> Vec<ListItem<'a>> {
        self.chosen()
            .iter()
            .flat_map(|choice| {
                let command = self.commands.get(&choice.repository.common_dir);
                let how = match (choice.lane.offer(), command) {
                    (Some(Offer::BuildOutput(output)), _) => {
                        format!("clean {}; the checkout stays", output.resources.join(", "))
                    }
                    (_, Some(command)) => format!("{command} {}", choice.lane.name),
                    _ => "clean, then git worktree remove".into(),
                };
                let ignored = &choice.lane.ignored;
                let names = ignored
                    .names
                    .iter()
                    .map(|name| format!("deletes ignored {name}"));
                let more = (ignored.omitted > 0)
                    .then(|| format!("deletes {} more ignored paths", ignored.omitted));
                std::iter::once(format!(
                    "{:>10}  {}  {how}",
                    size(choice.bytes()),
                    choice.id()
                ))
                .chain(names.chain(more).map(|line| format!("{:>12}{line}", "")))
                .map(ListItem::new)
                .collect::<Vec<_>>()
            })
            .collect()
    }
}

/// Lets a person choose lanes, the ready ones ticked. Returns what they
/// confirmed, which is nothing when they quit.
pub fn run_stale<'a>(engine: &Engine, survey: &'a Survey) -> Result<Vec<Choice<'a>>> {
    let commands = engine
        .enrollments()?
        .into_iter()
        .filter(|e| !e.remove_command.is_empty())
        .map(|e| (e.common_dir, e.remove_command.join(" ")))
        .collect();
    let mut checklist = Checklist::new(survey, commands);
    let (_guard, mut terminal) = open()?;
    loop {
        terminal.draw(|frame| draw_stale(frame, &checklist))?;
        if let Some(key) = next_key()? {
            checklist.press(key);
        }
        match checklist.step {
            Step::Confirmed => return Ok(checklist.chosen()),
            Step::Cancelled => return Ok(vec![]),
            Step::Choosing | Step::Reviewing => {}
        }
    }
}

fn draw_stale(frame: &mut Frame<'_>, checklist: &Checklist<'_>) {
    let vertical =
        Layout::vertical([Constraint::Min(5), Constraint::Length(4)]).split(frame.area());
    let reviewing = checklist.step == Step::Reviewing;
    let (title, items, keys) = if reviewing {
        (
            format!("Go ahead? Every branch stays · {}", checklist.total()),
            checklist.review(),
            "y confirm · arrows scroll · Esc back · q quit, nothing changed",
        )
    } else {
        (
            format!(
                "Stale lanes · surveyed {} · {}",
                age(checklist.surveyed_at),
                checklist.total()
            ),
            checklist.list(),
            "arrows move · space tick · Enter review · q quit, nothing changed",
        )
    };
    let list = List::new(items)
        .block(Block::default().title(title).borders(Borders::ALL))
        .highlight_style(Style::default().fg(Color::Cyan));
    let mut state = ListState::default().with_selected(Some(if reviewing {
        checklist.reviewed
    } else {
        checklist.cursor
    }));
    frame.render_stateful_widget(list, vertical[0], &mut state);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(keys),
            Line::from(checklist.message.as_str()).style(Style::default().fg(Color::Yellow)),
        ])
        .wrap(Wrap { trim: false })
        .block(Block::default().borders(Borders::ALL)),
        vertical[1],
    );
}

fn draw(frame: &mut Frame<'_>, app: &App) {
    let vertical = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Length(6),
    ])
    .split(frame.area());
    let selected = app
        .workspaces
        .iter()
        .find(|w| w.id == app.workspace || w.path.to_string_lossy() == app.workspace);
    let primary = selected.is_some_and(|w| w.primary);
    let heading = format!(
        "{}{} · {} registered",
        selected
            .map(|w| w.path.to_string_lossy().into_owned())
            .unwrap_or_else(|| app.workspace.clone()),
        if primary { " [PRIMARY: protected]" } else { "" },
        app.workspaces.len()
    );
    frame.render_widget(
        Paragraph::new(heading).block(
            Block::default()
                .title("TreeTender · [ / ] switch workspace")
                .borders(Borders::ALL),
        ),
        vertical[0],
    );
    let middle = Layout::horizontal([Constraint::Percentage(35), Constraint::Percentage(65)])
        .split(vertical[1]);
    let items: Vec<ListItem<'_>> = app
        .resources
        .iter()
        .map(|r| {
            ListItem::new(format!(
                "{} {} · {}",
                if app.retained.contains(&r.resource_id) {
                    "keep"
                } else {
                    "    "
                },
                r.resource_id,
                r.state
            ))
        })
        .collect();
    let list = List::new(items)
        .block(
            Block::default()
                .title("Resources · space retains")
                .borders(Borders::ALL),
        )
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");
    let mut state =
        ListState::default().with_selected((!app.resources.is_empty()).then_some(app.cursor));
    frame.render_stateful_widget(list, middle[0], &mut state);
    frame.render_widget(
        Paragraph::new(app.detail.as_str())
            .block(
                Block::default()
                    .title(if app.plan.is_some() {
                        "Review plan · PgUp/PgDn"
                    } else {
                        "State / result · PgUp/PgDn"
                    })
                    .borders(Borders::ALL),
            )
            .scroll((app.scroll, 0)),
        middle[1],
    );
    let footer = vec![
        Line::from(
            "1 prepare  2 build  3 check  4 start  5 stop  6 clean  7 forget selected  8 adopt selected  9 unregister removed",
        ),
        Line::from("a apply reviewed plan · r register · g refresh · Esc cancel · q quit"),
        Line::from(app.message.as_str()).style(Style::default().fg(Color::Yellow)),
    ];
    frame.render_widget(
        Paragraph::new(footer)
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::ALL)),
        vertical[2],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use treetender::stale::{BuildOutput, Ignored, Lane, MergeProof, Repository};

    #[test]
    fn passive_inventory_renders_without_allocations_or_observations() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let initialized = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .arg(&repo)
            .status()
            .unwrap();
        assert!(initialized.success());
        std::fs::write(
            repo.join("treetender.toml"),
            include_str!("../examples/inventory.toml"),
        )
        .unwrap();
        let engine = Engine::open(temp.path().join("state")).unwrap();
        let workspace = engine.register(&repo).unwrap();
        let mut app = App::new(workspace.id);
        app.refresh(&engine).unwrap();
        assert_eq!(app.resources.len(), 2);
        assert!(
            app.resources
                .iter()
                .all(|row| row.state.contains("passive"))
        );
        let mut terminal = Terminal::new(TestBackend::new(130, 30)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("database-server"));
        assert!(text.contains("passive"));
        let status = engine.status(&app.workspace).unwrap();
        assert!(status.observations.is_empty());
        assert!(status.resources.is_empty());
    }

    #[test]
    fn blocked_plan_is_visible_and_can_be_cancelled_without_effects() {
        let mut app = App::new("fixture".into());
        app.message = "Blocked: primary resources are protected".into();
        app.detail = "shared development database: excluded".into();
        let mut terminal = Terminal::new(TestBackend::new(100, 25)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let buffer = terminal.backend().buffer();
        let text = buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("primary resources are protected"));
        assert!(text.contains("shared development database: excluded"));
        assert!(text.contains("a apply reviewed plan"));
        assert!(app.plan.is_none());
    }

    fn lane(name: &str, mebibytes: u64, standing: Standing) -> Lane {
        Lane {
            name: name.into(),
            path: PathBuf::from("/lanes").join(name),
            branch: Some(name.into()),
            head: "0".repeat(40),
            bytes: Some(mebibytes << 20),
            uncommitted: 0,
            last_activity: Some(0),
            standing,
            build_output: None,
            ignored: Ignored::default(),
            touched: false,
        }
    }

    fn repository(name: &str, lanes: Vec<Lane>) -> Repository {
        Repository {
            name: name.into(),
            common_dir: PathBuf::from("/").join(name),
            primary_path: PathBuf::from("/").join(name),
            issue: None,
            lanes,
        }
    }

    /// The screen's lines.
    fn screen(checklist: &Checklist<'_>) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal.draw(|frame| draw_stale(frame, checklist)).unwrap();
        let cells = &terminal.backend().buffer().content;
        cells
            .chunks(100)
            .map(|line| line.iter().map(|cell| cell.symbol()).collect())
            .collect()
    }

    #[test]
    fn ready_lanes_are_ticked_and_the_total_follows_the_ticks() {
        let ready = || Standing::Ready {
            merged: MergeProof::Ancestor,
        };
        let mut idle = lane("idle", 60, Standing::Unmerged);
        idle.build_output = Some(BuildOutput {
            resources: vec!["cargo-target".into()],
            bytes: Some(50 << 20),
        });
        let survey = Survey {
            version: 1,
            surveyed_at: 0,
            repositories: vec![
                repository(
                    "app",
                    vec![
                        lane("done", 30, ready()),
                        lane("fresh", 5, Standing::Recent),
                        lane("open", 70, Standing::Unmerged),
                        idle,
                    ],
                ),
                repository(
                    "tool",
                    vec![
                        lane("shipped", 12, ready()),
                        lane(
                            "dirty",
                            90,
                            Standing::Kept {
                                reasons: vec!["1 uncommitted change".into()],
                            },
                        ),
                    ],
                ),
            ],
        };
        let commands = [(PathBuf::from("/tool"), "bin/remove".to_owned())].into();
        let mut checklist = Checklist::new(&survey, commands);
        let press = |checklist: &mut Checklist<'_>, codes: &[KeyCode]| {
            for code in codes {
                checklist.press(KeyEvent::from(*code));
            }
        };
        let shows = |checklist: &Checklist<'_>, parts: &[&str]| {
            let lines = screen(checklist);
            assert!(
                lines
                    .iter()
                    .any(|line| parts.iter().all(|part| line.contains(part))),
                "{parts:?} not in {lines:#?}"
            );
        };
        shows(&checklist, &["surveyed", "2 ticked, 42.0 MiB"]);
        shows(&checklist, &["[x]", "done"]);
        shows(&checklist, &["[ ]", "fresh"]);
        shows(&checklist, &["dirty", "1 uncommitted change"]);
        let boxes = screen(&checklist).join("").matches('[').count();
        assert_eq!(boxes, 4, "a lane that offers nothing has no box");
        shows(&checklist, &["[ ]", "idle", "idle build output 50.0 MiB"]);

        press(&mut checklist, &[KeyCode::Char('y')]);
        assert!(checklist.step == Step::Choosing, "y confirms only a review");
        press(&mut checklist, &[KeyCode::Char(' ')]);
        shows(&checklist, &["1 ticked, 12.0 MiB"]);
        press(&mut checklist, &[KeyCode::Down, KeyCode::Char(' ')]);
        shows(&checklist, &["2 ticked, 17.0 MiB"]);
        press(&mut checklist, &[KeyCode::Down, KeyCode::Char(' ')]);
        shows(&checklist, &["open stays: it holds unmerged commits"]);
        press(&mut checklist, &[KeyCode::Down, KeyCode::Char(' ')]);
        shows(&checklist, &["3 ticked, 67.0 MiB"]);
        press(
            &mut checklist,
            &[KeyCode::Down, KeyCode::Down, KeyCode::Char(' ')],
        );
        shows(&checklist, &["dirty stays: 1 uncommitted change"]);
        shows(&checklist, &["3 ticked, 67.0 MiB"]);

        press(&mut checklist, &[KeyCode::Enter]);
        shows(&checklist, &["app/fresh", "git worktree remove"]);
        shows(&checklist, &["tool/shipped", "bin/remove shipped"]);
        shows(&checklist, &["50.0 MiB", "app/idle", "the checkout stays"]);
        press(&mut checklist, &[KeyCode::Enter]);
        assert!(checklist.step == Step::Reviewing);
        press(&mut checklist, &[KeyCode::Esc, KeyCode::Enter]);
        press(&mut checklist, &[KeyCode::Char('y')]);
        assert!(checklist.step == Step::Confirmed);
        let chosen: Vec<String> = checklist.chosen().iter().map(Choice::id).collect();
        assert_eq!(chosen, ["app/fresh", "app/idle", "tool/shipped"]);
    }

    #[test]
    fn the_list_counts_ignored_files_and_the_review_names_them() {
        let mut done = lane(
            "done",
            1,
            Standing::Ready {
                merged: MergeProof::Ancestor,
            },
        );
        done.ignored = Ignored {
            names: (0..20).map(|n| format!("secret-{n:02}")).collect(),
            omitted: 7,
            digest: Some("all".into()),
        };
        let survey = Survey {
            version: 1,
            surveyed_at: 0,
            repositories: vec![repository("app", vec![done])],
        };
        let mut checklist = Checklist::new(&survey, BTreeMap::new());
        let list = screen(&checklist).join("");
        assert!(list.contains("27 ignored paths"), "{list}");
        assert!(!list.contains("secret-00"), "{list}");

        checklist.press(KeyEvent::from(KeyCode::Enter));
        let review = screen(&checklist).join("");
        assert!(review.contains("deletes ignored secret-00"), "{review}");
        for _ in 0..40 {
            checklist.press(KeyEvent::from(KeyCode::Down));
        }
        let end = screen(&checklist).join("");
        assert!(end.contains("deletes ignored secret-19"), "{end}");
        assert!(end.contains("deletes 7 more ignored paths"), "{end}");
    }

    #[test]
    fn a_review_longer_than_the_screen_scrolls_to_its_last_lane() {
        let lanes = (0..40)
            .map(|n| {
                let merged = MergeProof::Ancestor;
                lane(&format!("lane-{n}"), 1, Standing::Ready { merged })
            })
            .collect();
        let survey = Survey {
            version: 1,
            surveyed_at: 0,
            repositories: vec![repository("app", lanes)],
        };
        let mut checklist = Checklist::new(&survey, BTreeMap::new());
        checklist.press(KeyEvent::from(KeyCode::Enter));
        let last = |checklist: &Checklist<'_>| screen(checklist).join("").contains("app/lane-39");
        assert!(!last(&checklist));
        for _ in 0..60 {
            checklist.press(KeyEvent::from(KeyCode::Down));
        }
        assert!(last(&checklist));
        checklist.press(KeyEvent::from(KeyCode::Up));
        assert!(checklist.step == Step::Reviewing);
        assert_eq!(checklist.reviewed, 38);
    }
}
