//! Event-driven Ratatui terminal interface for Yoinker.
//! Redraws strictly on terminal input/resize or pushed IPC events from `yoinkerd`.
//! Closing the TUI never stops `yoinkerd`.

use crate::adb::protocol::AdbConnectionState;
use crate::config::YoinkerPaths;
use crate::error::{Result, YoinkerError};
use crate::handoff::HandoffPhase;
use crate::ipc::{
    DaemonEvent, DaemonStatusSnapshot, IpcRequest, IpcResponse, read_ipc_line, send_ipc_request,
    subscribe_ipc_events,
};
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use std::io;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TuiOverlay {
    None,
    Logs,
    SelectDevice,
}

struct TuiState {
    status: Option<DaemonStatusSnapshot>,
    logs: Vec<String>,
    overlay: TuiOverlay,
    device_cursor: usize,
    banner: Option<(String, bool)>,
    daemon_alive: bool,
    current_phase: HandoffPhase,
}

impl TuiState {
    fn new(initial: DaemonStatusSnapshot) -> Self {
        Self {
            current_phase: initial.handoff_phase,
            status: Some(initial),
            logs: Vec::new(),
            overlay: TuiOverlay::None,
            device_cursor: 0,
            banner: None,
            daemon_alive: true,
        }
    }
}

/// Run the interactive Ratatui TUI against a running `yoinkerd`.
pub async fn run_tui(paths: &YoinkerPaths) -> Result<()> {
    let initial = match send_ipc_request(paths, &IpcRequest::GetStatus { refresh: true }).await? {
        IpcResponse::Status(s) => *s,
        IpcResponse::Error { message, .. } => return Err(YoinkerError::DaemonUnavailable(message)),
        _ => return Err(YoinkerError::Ipc("unexpected response to GetStatus".into())),
    };

    let mut sub_reader = subscribe_ipc_events(paths).await?;
    let mut state = TuiState::new(initial);

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let res = run_tui_loop(paths, &mut terminal, &mut sub_reader, &mut state).await;

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();
    res
}

async fn run_tui_loop(
    paths: &YoinkerPaths,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    sub_reader: &mut tokio::io::BufReader<tokio::net::UnixStream>,
    state: &mut TuiState,
) -> Result<()> {
    let mut key_stream = EventStream::new();
    let (action_tx, mut action_rx) =
        tokio::sync::mpsc::channel::<(String, bool, Option<DaemonStatusSnapshot>)>(8);

    terminal.draw(|f| render_ui(f, state))?;

    loop {
        tokio::select! {
            maybe_ev = key_stream.next() => {
                let Some(ev_res) = maybe_ev else { break; };
                match ev_res {
                    Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                            break;
                        }
                        if handle_key(paths, key.code, state, &action_tx).await {
                            break;
                        }
                        terminal.draw(|f| render_ui(f, state))?;
                    }
                    Ok(Event::Resize(_, _)) => {
                        terminal.draw(|f| render_ui(f, state))?;
                    }
                    Ok(_) => {}
                    Err(e) => return Err(YoinkerError::Io(e)),
                }
            }
            ipc_res = read_ipc_line(sub_reader) => {
                match ipc_res {
                    Ok(Some(line)) => {
                        if let Ok(ev) = serde_json::from_str::<DaemonEvent>(&line) {
                            match ev {
                                DaemonEvent::StatusUpdated(snap) => {
                                    state.current_phase = snap.handoff_phase;
                                    state.status = Some(*snap);
                                    state.daemon_alive = true;
                                }
                                DaemonEvent::HandoffPhaseChanged { phase } => {
                                    state.current_phase = phase;
                                }
                                DaemonEvent::LogLine { line } => {
                                    state.logs.push(line);
                                    if state.logs.len() > 200 {
                                        state.logs.remove(0);
                                    }
                                }
                                DaemonEvent::DaemonStopping => {
                                    state.daemon_alive = false;
                                    state.banner = Some(("Daemon stopped".into(), true));
                                }
                            }
                            terminal.draw(|f| render_ui(f, state))?;
                        }
                    }
                    Ok(None) | Err(_) => {
                        state.daemon_alive = false;
                        state.banner = Some(("Lost connection to yoinkerd".into(), true));
                        terminal.draw(|f| render_ui(f, state))?;
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        if let Ok(new_sub) = subscribe_ipc_events(paths).await {
                            *sub_reader = new_sub;
                            state.daemon_alive = true;
                            state.banner = Some(("Reconnected to yoinkerd".into(), false));
                            terminal.draw(|f| render_ui(f, state))?;
                        }
                    }
                }
            }
            Some((msg, is_err, maybe_snap)) = action_rx.recv() => {
                state.banner = Some((msg, is_err));
                if let Some(s) = maybe_snap {
                    state.current_phase = s.handoff_phase;
                    state.status = Some(s);
                }
                terminal.draw(|f| render_ui(f, state))?;
            }
        }
    }
    Ok(())
}

/// Returns `true` if TUI should exit.
async fn handle_key(
    paths: &YoinkerPaths,
    code: KeyCode,
    state: &mut TuiState,
    action_tx: &tokio::sync::mpsc::Sender<(String, bool, Option<DaemonStatusSnapshot>)>,
) -> bool {
    match state.overlay {
        TuiOverlay::Logs => {
            if matches!(
                code,
                KeyCode::Esc
                    | KeyCode::Char('l')
                    | KeyCode::Char('L')
                    | KeyCode::Char('q')
                    | KeyCode::Char('Q')
            ) {
                state.overlay = TuiOverlay::None;
            }
            return false;
        }
        TuiOverlay::SelectDevice => {
            let count = state
                .status
                .as_ref()
                .map(|s| {
                    s.host_bluetooth
                        .devices
                        .iter()
                        .filter(|d| d.is_audio_device && d.paired)
                        .count()
                })
                .unwrap_or(0);
            match code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => {
                    state.overlay = TuiOverlay::None;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    state.device_cursor = state.device_cursor.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if count > 0 && state.device_cursor + 1 < count {
                        state.device_cursor += 1;
                    }
                }
                KeyCode::Enter => {
                    if let Some(st) = &state.status {
                        let audio_devs: Vec<_> = st
                            .host_bluetooth
                            .devices
                            .iter()
                            .filter(|d| d.is_audio_device && d.paired)
                            .collect();
                        if let Some(chosen) = audio_devs.get(state.device_cursor) {
                            let paths_c = paths.clone();
                            let name = chosen.alias.clone();
                            let mac = chosen.address.clone();
                            let tx = action_tx.clone();
                            tokio::spawn(async move {
                                let req = IpcRequest::RegisterDevice {
                                    name: name.clone(),
                                    mac: mac.clone(),
                                    kind: Default::default(),
                                    multipoint: false,
                                    select: true,
                                };
                                match send_ipc_request(&paths_c, &req).await {
                                    Ok(IpcResponse::Ack { message }) => {
                                        let snap = fetch_snap(&paths_c).await;
                                        let _ = tx.send((message, false, snap)).await;
                                    }
                                    Ok(IpcResponse::Error { message, .. }) => {
                                        let _ = tx.send((message, true, None)).await;
                                    }
                                    Err(e) => {
                                        let _ = tx.send((e.to_string(), true, None)).await;
                                    }
                                    _ => {}
                                }
                            });
                        }
                    }
                    state.overlay = TuiOverlay::None;
                }
                _ => {}
            }
            return false;
        }
        TuiOverlay::None => {}
    }

    match code {
        KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => return true,
        KeyCode::Char('y') | KeyCode::Char('Y') => {
            state.banner = Some(("Starting Yoink to PC...".into(), false));
            spawn_ipc_action(paths, IpcRequest::Yoink { device: None }, action_tx);
        }
        KeyCode::Char('r') | KeyCode::Char('R') => {
            state.banner = Some(("Starting Yeet to phone...".into(), false));
            spawn_ipc_action(paths, IpcRequest::Yeet { device: None }, action_tx);
        }
        KeyCode::Char('t') | KeyCode::Char('T') => {
            state.banner = Some(("Toggling audio connection...".into(), false));
            spawn_ipc_action(paths, IpcRequest::Toggle { device: None }, action_tx);
        }
        KeyCode::Char('c') | KeyCode::Char('C') => {
            state.banner = Some(("Reconnecting wireless ADB...".into(), false));
            spawn_ipc_action(paths, IpcRequest::ReconnectPhone, action_tx);
        }
        KeyCode::Char('d') | KeyCode::Char('D') => {
            state.device_cursor = 0;
            state.overlay = TuiOverlay::SelectDevice;
        }
        KeyCode::Char('l') | KeyCode::Char('L') => {
            let paths_c = paths.clone();
            if let Ok(IpcResponse::Logs { lines }) =
                send_ipc_request(&paths_c, &IpcRequest::GetLogs { limit: 100 }).await
            {
                state.logs = lines;
            }
            state.overlay = TuiOverlay::Logs;
        }
        _ => {}
    }
    false
}

fn spawn_ipc_action(
    paths: &YoinkerPaths,
    req: IpcRequest,
    tx: &tokio::sync::mpsc::Sender<(String, bool, Option<DaemonStatusSnapshot>)>,
) {
    let paths_c = paths.clone();
    let tx_c = tx.clone();
    tokio::spawn(async move {
        match send_ipc_request(&paths_c, &req).await {
            Ok(IpcResponse::Handoff(rep)) => {
                let snap = fetch_snap(&paths_c).await;
                let _ = tx_c
                    .send((
                        format!("{} ({} ms)", rep.summary, rep.elapsed_ms),
                        false,
                        snap,
                    ))
                    .await;
            }
            Ok(IpcResponse::Status(snap)) => {
                let msg = format!("ADB state: {:?}", snap.adb_state);
                let _ = tx_c.send((msg, false, Some(*snap))).await;
            }
            Ok(IpcResponse::Ack { message }) => {
                let snap = fetch_snap(&paths_c).await;
                let _ = tx_c.send((message, false, snap)).await;
            }
            Ok(IpcResponse::Error { message, .. }) => {
                let _ = tx_c.send((message, true, None)).await;
            }
            Err(e) => {
                let _ = tx_c.send((e.to_string(), true, None)).await;
            }
            _ => {}
        }
    });
}

async fn fetch_snap(paths: &YoinkerPaths) -> Option<DaemonStatusSnapshot> {
    if let Ok(IpcResponse::Status(s)) =
        send_ipc_request(paths, &IpcRequest::GetStatus { refresh: false }).await
    {
        Some(*s)
    } else {
        None
    }
}

fn render_ui(f: &mut ratatui::Frame<'_>, state: &TuiState) {
    let area = f.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(12),
            Constraint::Length(9),
            Constraint::Min(4),
        ])
        .split(area);

    let (phone_name, adb_str, adb_color, ep_str, bt_str, dev_str, loc_str, last_str, errs) =
        if let Some(st) = &state.status {
            let p_name = st
                .selected_phone
                .as_ref()
                .map(|p| p.display_name.clone())
                .unwrap_or_else(|| "(none configured)".into());
            let (adb_s, adb_c) = match st.adb_state {
                AdbConnectionState::Connected => ("Connected", Color::Green),
                AdbConnectionState::Offline => ("Offline", Color::Yellow),
                AdbConnectionState::Unauthorized => ("Unauthorized (approve on phone)", Color::Red),
                AdbConnectionState::BlockedByNetworkPolicy => {
                    ("Blocked (untrusted Wi-Fi)", Color::Yellow)
                }
                AdbConnectionState::DisabledOrUnreachable => ("Unreachable / Disabled", Color::Red),
                AdbConnectionState::Disconnected => ("Disconnected", Color::Yellow),
            };
            let ep = st.phone_endpoint.clone().unwrap_or_else(|| "-".into());
            let bt = if st.host_bluetooth.any_adapter_ready() {
                "Ready"
            } else if st.host_bluetooth.adapters.is_empty() {
                "No adapter"
            } else {
                "Powered off"
            };
            let dev = st
                .selected_device
                .as_ref()
                .map(|d| format!("{} ({})", d.name, d.mac))
                .unwrap_or_else(|| "(none selected)".into());
            let loc = st.selected_device_location.to_string();
            let last = st
                .last_handoff
                .as_ref()
                .map(|h| format!("{} ({} ms)", h.summary, h.elapsed_ms))
                .unwrap_or_else(|| "None".into());
            (
                p_name,
                adb_s,
                adb_c,
                ep,
                bt,
                dev,
                loc,
                last,
                st.recent_errors.clone(),
            )
        } else {
            (
                "-".into(),
                "Unknown",
                Color::Yellow,
                "-".into(),
                "Unknown",
                "-".into(),
                "Unknown".into(),
                "None".into(),
                Vec::new(),
            )
        };

    let daemon_span = if state.daemon_alive {
        Span::styled("Running", Style::default().fg(Color::Green))
    } else {
        Span::styled("Stopped", Style::default().fg(Color::Red))
    };

    let status_lines = vec![
        kv_line("Phone", Span::raw(phone_name)),
        kv_line("ADB", Span::styled(adb_str, Style::default().fg(adb_color))),
        kv_line("Endpoint", Span::raw(ep_str)),
        kv_line("Bluetooth", Span::raw(bt_str)),
        kv_line("Headphones", Span::raw(dev_str)),
        kv_line(
            "Location",
            Span::styled(loc_str, Style::default().fg(Color::Cyan)),
        ),
        kv_line("Operation", Span::raw(state.current_phase.to_string())),
        kv_line("Last Handoff", Span::raw(last_str)),
        kv_line("Daemon", daemon_span),
    ];

    let top = Paragraph::new(status_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(
                " YOINKER ",
                Style::default().add_modifier(Modifier::BOLD),
            ))
            .title_alignment(Alignment::Center),
    );
    f.render_widget(top, chunks[0]);

    let actions = vec![
        Line::from(" [Y] Yoink to PC        [R] Yeet to phone"),
        Line::from(" [T] Toggle connection  [D] Select device"),
        Line::from(" [C] Reconnect phone    [L] Logs"),
        Line::from(" [Q] Close TUI (daemon keeps running)"),
    ];
    let mid = Paragraph::new(actions).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Controls ")
            .title_alignment(Alignment::Center),
    );
    f.render_widget(mid, chunks[1]);

    let mut bottom_lines = Vec::new();
    if let Some((msg, is_err)) = &state.banner {
        let color = if *is_err { Color::Red } else { Color::Green };
        bottom_lines.push(Line::from(Span::styled(
            msg.clone(),
            Style::default().fg(color),
        )));
    }
    for e in errs.iter().rev().take(3) {
        bottom_lines.push(Line::from(Span::styled(
            format!("Err: {e}"),
            Style::default().fg(Color::Red),
        )));
    }
    let bot = Paragraph::new(bottom_lines)
        .wrap(Wrap { trim: true })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Activity ")
                .title_alignment(Alignment::Center),
        );
    f.render_widget(bot, chunks[2]);

    match state.overlay {
        TuiOverlay::Logs => {
            let popup = centered_rect(85, 75, area);
            f.render_widget(Clear, popup);
            let lines: Vec<Line<'_>> = if state.logs.is_empty() {
                vec![Line::from("(no daemon logs yet)")]
            } else {
                state
                    .logs
                    .iter()
                    .rev()
                    .take(30)
                    .rev()
                    .map(|l| Line::from(l.as_str()))
                    .collect()
            };
            let w = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Logs [Esc/L to close] ")
                    .title_alignment(Alignment::Center),
            );
            f.render_widget(w, popup);
        }
        TuiOverlay::SelectDevice => {
            let popup = centered_rect(70, 60, area);
            f.render_widget(Clear, popup);
            let items: Vec<ListItem<'_>> = state
                .status
                .as_ref()
                .map(|st| {
                    st.host_bluetooth
                        .devices
                        .iter()
                        .filter(|d| d.is_audio_device && d.paired)
                        .map(|d| {
                            let mark = if d.connected { "connected" } else { "idle" };
                            ListItem::new(format!("{} ({}) [{}]", d.alias, d.address, mark))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut list_state = ListState::default();
            if !items.is_empty() {
                list_state.select(Some(state.device_cursor.min(items.len() - 1)));
            }
            let list = List::new(items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(" Select Audio Device [Enter=Select, Esc=Cancel] ")
                        .title_alignment(Alignment::Center),
                )
                .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
            f.render_stateful_widget(list, popup, &mut list_state);
        }
        TuiOverlay::None => {}
    }
}

fn kv_line<'a>(label: &'a str, val: Span<'a>) -> Line<'a> {
    Line::from(vec![
        Span::styled(format!(" {:<13}", label), Style::default().fg(Color::Gray)),
        val,
    ])
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vert[1])[1]
}
