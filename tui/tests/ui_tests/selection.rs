//! End-to-end pointer tests using actual rendered rows, without changing the host clipboard.
use super::*;
use vela_tui::config::PathLinkModifier;
use vela_tui::contracts::selection::PathLink;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Fixture {
    store: AppStore,
    visual: VisualRuntime,
    input: InputTranslator,
    hits: HitMap,
    now: Instant,
}

impl Fixture {
    fn new(text: &str) -> Result<Self> {
        let now = Instant::now();
        let mut store = AppStore::with_tui_config(TuiConfig::default());
        store.ui_view.scene = SceneState::Workspace;
        let meta = dummy_meta("selection", "selection", ".").ok_or("session")?;
        let id = meta.session_id.clone();
        let mut ws = SessionState::from_meta(meta);
        ws.timeline_mut().push(TimelineItem::AssistantTurn {
            citations: Vec::new(),
            id: TimelineItemId::next(),
            run_id: RunId::new("copy")?,
            step_index: StepIndex::FIRST,
            text: text.to_owned(),
            truncated: false,
        });
        store.sessions.active_session_id = Some(id.clone());
        store.sessions.session_states.insert(id, ws);
        let (input, _) = InputTranslator::new(store.config.tui_config.input.clone());
        Ok(Self {
            store,
            input,
            now,
            hits: HitMap::new(),
            visual: VisualRuntime::with_seed_and_origin(9, now, ColorDepth::TrueColor),
        })
    }

    fn draw(&mut self, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let (buf, hits) = render_to_buffer(width, height, &self.store, &mut self.visual, self.now);
        self.hits = hits;
        buf
    }

    fn send(&mut self, raw: RawInput) -> Vec<StateEffect> {
        self.now += Duration::from_millis(10);
        self.input
            .translate_at(raw, &self.store.to_input_context(&self.hits), self.now)
            .map_or_default(|event| {
                StateHandler::new().handle_with_scroll_extents(
                    &mut self.store,
                    StateEvent::Input(event),
                    self.now,
                    self.hits.scroll_extents(),
                )
            })
    }

    fn selected(&self) -> Option<String> {
        self.store
            .ui_view
            .selection
            .as_ref()
            .map(|selection| selection.text())
    }

    fn drag(&mut self, (x, y): (u16, u16), (end, row): (u16, u16)) -> Vec<StateEffect> {
        assert_eq!(self.send(RawInput::mouse_left_down(x, y)).len(), 0);
        assert_eq!(self.send(RawInput::mouse_left_drag(end, row)).len(), 0);
        self.send(RawInput::mouse_left_up(end, row))
    }

    fn click(&mut self, (x, y): (u16, u16)) {
        self.send(RawInput::mouse_left_down(x, y));
        self.send(RawInput::mouse_left_up(x, y));
    }

    fn link_click(&mut self, (x, y): (u16, u16), modifier: KeyModifiers) -> Vec<StateEffect> {
        assert_eq!(
            self.send(RawInput::modified_left_down(x, y, modifier))
                .len(),
            0
        );
        self.send(RawInput::mouse_left_up(x, y))
    }

    fn modifier(&mut self, modifier: PathLinkModifier) {
        self.store.config.tui_config.input.path_link_modifier = modifier;
        let _ = self
            .input
            .apply_config(self.store.config.tui_config.input.clone());
    }
}

#[test]
fn same_named_files_use_the_file_popup_without_editing_or_submitting_the_draft() -> Result {
    let mut f = Fixture::new("内置预设 `models.toml`")?;
    f.modifier(PathLinkModifier::Ctrl);
    f.send(RawInput::paste("keep this draft"));
    f.send(RawInput::key_press(KeyCode::Left, KeyModifiers::NONE));
    let draft = f.store.composer.buffer.clone();
    let root = std::env::current_dir()?;
    let session_id = f
        .store
        .sessions
        .active_session_id
        .clone()
        .ok_or("session")?;
    let names = ["core/models.toml", "my presets/models.toml"];
    let choices = StateEvent::PathChoices {
        input_id: 0,
        session_id,
        root: root.clone(),
        paths: names.map(String::from).into(),
    };
    let handler = StateHandler::new();
    for mode in ["keyboard", "mouse", "cancel"] {
        let pos = locate(&f.draw(90, 24), "models.toml")?;
        assert_eq!(
            f.link_click(pos, KeyModifiers::CTRL),
            [StateEffect::OpenPath(PathLink::WorkspaceFile(
                PathBuf::from("./models.toml")
            ))]
        );
        assert_eq!(handler.handle(&mut f.store, choices.clone()).len(), 0);
        let buf = f.draw(90, 24);
        let text = buffer_all_text(&buf);
        assert!(text.contains("Open file") && text.contains("1/2"), "{text}");
        let (x, y) = locate(&buf, names[0])?;
        let second = locate(&buf, names[1])?;
        let expected = |index: usize| {
            [StateEffect::OpenPath(PathLink::Exact(
                root.join(names[index]),
            ))]
        };
        match mode {
            "keyboard" => {
                assert_eq!(
                    f.send(RawInput::key_press(KeyCode::Down, KeyModifiers::NONE))
                        .len(),
                    0
                );
                assert!(buffer_all_text(&f.draw(90, 24)).contains("2/2"));
                assert_eq!(
                    f.send(RawInput::key_press(KeyCode::Enter, KeyModifiers::NONE)),
                    expected(1)
                );
            }
            "mouse" => {
                assert_eq!(f.send(RawInput::wheel_down(second.0, second.1)).len(), 0);
                assert!(buffer_all_text(&f.draw(90, 24)).contains("2/2"));
                assert_eq!(f.send(RawInput::mouse_left_down(x, y)), expected(0));
                assert_eq!(f.send(RawInput::mouse_left_up(x, y)).len(), 0);
            }
            _ => assert_eq!(
                f.send(RawInput::key_press(KeyCode::Esc, KeyModifiers::NONE))
                    .len(),
                0
            ),
        }
        assert!(f.store.composer.completion.is_none());
        assert_eq!(f.store.composer.buffer, draft);
    }
    f.store.sessions.active_session_id = Some(SessionId::new("switched")?);
    assert_eq!(handler.handle(&mut f.store, choices).len(), 0);
    assert!(f.store.composer.completion.is_none());
    Ok(())
}

#[test]
fn long_file_choices_show_different_directories_and_open_the_unclipped_path() -> Result {
    let mut f = Fixture::new("预设 `models.toml`")?;
    let root = std::env::current_dir()?;
    let prefix = "a/very/long/项目/with/a/shared/prefix";
    let paths = ["alpha", "beta"].map(|dir| format!("{prefix}/{dir}/models.toml"));
    let event = StateEvent::PathChoices {
        input_id: 0,
        session_id: f
            .store
            .sessions
            .active_session_id
            .clone()
            .ok_or("session")?,
        root: root.clone(),
        paths: paths.to_vec(),
    };
    assert_eq!(StateHandler::new().handle(&mut f.store, event).len(), 0);
    let buf = f.draw(38, 24);
    let _ = locate(&buf, "…/alpha/models.toml")?;
    let (x, y) = locate(&buf, "…/beta/models.toml")?;
    assert_eq!(
        f.send(RawInput::mouse_left_down(x, y)),
        [StateEffect::OpenPath(PathLink::Exact(root.join(&paths[1])))]
    );
    Ok(())
}

#[test]
fn path_links_search_only_for_bare_names_in_assistant_prose() -> Result {
    let mut f = Fixture::new(
        "内置预设 `models.toml:12:3` 和 [说明](notes.md#L8)\n\n`./other.toml` 和 `docs/`",
    )?;
    f.modifier(PathLinkModifier::Ctrl);
    let root = std::env::current_dir()?.join("session");
    f.store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?
        .meta
        .working_directory
        .clone_from(&root);
    let buf = f.draw(80, 24);
    for (label, name) in [("models.toml", "models.toml"), ("说", "notes.md")] {
        let pos = locate(&buf, label)?;
        assert!(buf[pos].modifier.contains(Modifier::UNDERLINED));
        assert_eq!(
            f.link_click(pos, KeyModifiers::CTRL),
            [StateEffect::OpenPath(PathLink::WorkspaceFile(
                root.join(name)
            ))]
        );
    }
    for path in ["./other.toml", "docs/"] {
        assert_eq!(
            f.link_click(locate(&buf, path)?, KeyModifiers::CTRL),
            [StateEffect::OpenPath(PathLink::Exact(root.join(path)))]
        );
    }
    Ok(())
}

#[test]
fn path_lists_in_inline_code_link_each_entry_separately() -> Result {
    let mut f = Fixture::new("已更新 `scripts/install.sh、README.md、README.zh.md` 三个文件")?;
    f.modifier(PathLinkModifier::Ctrl);
    let root = std::env::current_dir()?.join("session");
    f.store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?
        .meta
        .working_directory
        .clone_from(&root);
    let buf = f.draw(80, 24);
    let sep = locate(&buf, "、")?;
    assert!(!buf[sep].modifier.contains(Modifier::UNDERLINED));
    let cases = [
        (
            "scripts/install.sh",
            PathLink::Exact(root.join("scripts/install.sh")),
        ),
        ("README.md", PathLink::WorkspaceFile(root.join("README.md"))),
        (
            "README.zh.md",
            PathLink::WorkspaceFile(root.join("README.zh.md")),
        ),
    ];
    for (label, target) in cases {
        let pos = locate(&buf, label)?;
        assert!(buf[pos].modifier.contains(Modifier::UNDERLINED), "{label}");
        assert_eq!(
            f.link_click(pos, KeyModifiers::CTRL),
            [StateEffect::OpenPath(target)],
            "{label}"
        );
    }
    Ok(())
}

#[test]
fn path_links_use_exact_cells_and_full_targets_across_wraps_and_tables() -> Result {
    let root = std::env::current_dir()?.join("workspace");
    let path = "src/中文 路径/abcdefghijklmnopqrstuvwxyz0123456789/target.rs";
    let mut f = Fixture::new(&format!(
        "> - 看 `{path}:42:3` 结束\n\n| one | two |\n| --- | ---: |\n| 中文 | [notes](docs/my%20notes.md#L8) |\n\n[web](https://example.org) and `cargo test`"
    ))?;
    f.store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?
        .meta
        .working_directory
        .clone_from(&root);
    f.modifier(PathLinkModifier::Ctrl);
    let buf = f.draw(42, 30);
    let (x, y) = locate(&buf, "src/")?;
    let tail = locate(&buf, "42:3")?;
    assert!(tail.1 > y);
    assert!(buf[(x, y)].modifier.contains(Modifier::UNDERLINED));
    for pos in [(x, y), tail] {
        assert_eq!(
            f.link_click(pos, KeyModifiers::CTRL),
            [StateEffect::OpenPath(PathLink::Exact(root.join(path)))]
        );
    }
    let (wide, row) = locate(&buf, "路")?;
    assert_eq!(
        f.link_click((wide + 1, row), KeyModifiers::CTRL),
        [StateEffect::OpenPath(PathLink::Exact(root.join(path)))]
    );
    assert_eq!(
        f.link_click(locate(&buf, "notes")?, KeyModifiers::CTRL),
        [StateEffect::OpenPath(PathLink::Exact(
            root.join("docs/my notes.md")
        ))]
    );
    for pos in [locate(&buf, "web")?, locate(&buf, "cargo")?, (x - 1, y)] {
        assert_eq!(f.link_click(pos, KeyModifiers::CTRL).len(), 0);
    }
    Ok(())
}

#[test]
fn path_links_respect_reload_drag_and_stream_changes() -> Result {
    let mut f = Fixture::new("start")?;
    let mut stream = ActiveStreamBuffer::new(RunId::new("live")?);
    stream.assistant_text = "`src/main.rs`".into();
    f.store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?
        .stream = Some(stream);
    f.modifier(PathLinkModifier::Alt);
    let (x, y) = locate(&f.draw(80, 24), "src/main")?;
    assert_eq!(f.link_click((x, y), KeyModifiers::CTRL).len(), 0);
    assert_eq!(
        f.link_click((x, y), KeyModifiers::ALT),
        [StateEffect::OpenPath(PathLink::Exact(PathBuf::from(
            "./src/main.rs"
        )))]
    );
    f.send(RawInput::modified_left_down(x, y, KeyModifiers::ALT));
    f.send(RawInput::mouse_left_drag(x + 2, y));
    assert_eq!(
        f.send(RawInput::mouse_left_up(x + 2, y)),
        copied("src", false)
    );
    f.send(RawInput::modified_left_down(x, y, KeyModifiers::ALT));
    f.store
        .sessions
        .active_session_state_mut()
        .and_then(|ws| ws.stream.as_mut())
        .ok_or("stream")?
        .assistant_text = "`src/next.rs`".into();
    f.draw(80, 24);
    assert_eq!(f.send(RawInput::mouse_left_up(x, y)).len(), 0);
    f.modifier(PathLinkModifier::Off);
    let buf = f.draw(80, 24);
    assert!(!buf[(x, y)].modifier.contains(Modifier::UNDERLINED));
    assert_eq!(f.link_click((x, y), KeyModifiers::ALT).len(), 0);
    Ok(())
}

fn file_card(name: &str, report: vela_protocol::FilesystemReport) -> Result<TimelineItem> {
    Ok(TimelineItem::ToolCallCard {
        id: TimelineItemId::next(),
        run_id: RunId::new("files-run")?,
        step_index: StepIndex::FIRST,
        tool_call_id: ToolCallId::new(name)?,
        tool_name: name.into(),
        risk_level: ToolRiskLevel::Mutating,
        args_summary: String::new(),
        command: None,
        task: None,
        detail_output: None,
        status: ToolCardStatus::Finished {
            success: true,
            duration: None,
            report: Some(report.into()),
            output_summary: String::new(),
            error_code: None,
            advisory: None,
            child: None,
        },
        collapsed: false,
    })
}

#[test]
fn single_and_batched_searches_show_each_query_and_link_only_the_path() -> Result {
    use serde_json::json;
    use vela_protocol::{FilesystemReport, FilesystemResult, FilesystemStats, FilesystemStatus};

    let mut f = Fixture::new("intro")?;
    f.modifier(PathLinkModifier::Ctrl);
    f.store.config.tui_config.ui.language = UiLanguage::English;
    let ws = f
        .store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?;
    let run = RunId::new("run")?;
    ws.stream = Some(ActiveStreamBuffer::new(run.clone()));
    let trace = TraceContext::new()
        .with_session_id(ws.meta.session_id.clone())
        .with_run_id(run)
        .with_step_index(StepIndex::FIRST);
    let op = |stats| FilesystemResult {
        path: Some(".".into()),
        stats,
        status: FilesystemStatus::Ok,
        continued: false,
        capture_limit: false,
        next_start_line: None,
    };
    let search = |hits, files| {
        op(FilesystemStats::Search {
            files,
            hits: Some(hits),
            preview: None,
        })
    };
    for (id, requests, ops) in [
        (
            "single",
            json!([{"op":"search","id":"s","query":"src/main.rs"}]),
            vec![search(1164, 208)],
        ),
        (
            "batch",
            json!([
                {"op":"search","id":"a","query":"first"},
                {"op":"search","id":"b","query":"第二项"},
                {"op":"search","id":"c","query":"last"},
                {"op":"list","id":"dir"}
            ]),
            vec![
                search(1115, 145),
                search(10, 10),
                search(2, 2),
                op(FilesystemStats::List { entries: 39 }),
            ],
        ),
    ] {
        let call = ToolCall {
            id: ToolCallId::new(id)?,
            name: "files".into(),
            arguments: ToolArguments::Valid(json!({"ops":requests})),
        };
        let outcome = ToolResult::success(call.id.clone(), "files", "PRIVATE", None)
            .outcome
            .with_report(FilesystemReport::Operations { ops });
        // A completion can arrive without a start event or any streamed arguments.
        let _ = StateHandler::new().handle_at(
            &mut f.store,
            StateEvent::CoreEvent(Box::new(VelaEvent {
                trace: trace.clone(),
                kind: VelaEventKind::ToolFinished(ToolFinished::from_call(&call, &outcome)),
                delivery_class: EventDeliveryClass::default(),
            })),
            f.now,
        );
    }
    let buf = f.draw(110, 24);
    let text = buffer_all_text(&buf);
    assert!(
        text.contains("search . · “src/main.rs” · 1164 hits · 208 files"),
        "{text}"
    );
    assert!(text.contains("search ×3 “first” “第二项” “last”"), "{text}");
    assert!(
        !buf[locate(&buf, "src/main.rs")?]
            .modifier
            .contains(Modifier::UNDERLINED)
    );
    let (x, y) = locate(&buf, "search .")?;
    assert!(buf[(x + 7, y)].modifier.contains(Modifier::UNDERLINED));
    f.click(locate(&buf, "Details")?);
    let expanded = buffer_all_text(&f.draw(100, 24));
    for row in [
        "1  search . · “first” · 1115 hits · 145 files",
        "2  search . · “第二项” · 10 hits · 10 files",
        "3  search . · “last” · 2 hits · 2 files",
        "4  list . · 39 entries",
    ] {
        assert!(expanded.contains(row), "{expanded}");
    }
    assert!(!expanded.contains("PRIVATE"));
    let narrow = buffer_all_text(&f.draw(48, 24));
    assert_eq!(narrow.matches("“src/main.rs”").count(), 1, "{narrow}");
    Ok(())
}

#[test]
fn path_links_on_tool_cards_preserve_disclosure_truncation_and_workspace_boundaries() -> Result {
    use vela_protocol::{
        CommitState, EditKind, EditResult, FilesystemReport, FilesystemResult, FilesystemStats,
        FilesystemStatus,
    };
    let mut f = Fixture::new("intro")?;
    f.modifier(PathLinkModifier::Ctrl);
    let path = "deep/nested/path/very-long-name-that-will-be-truncated.txt";
    let edit = file_card(
        "edit",
        FilesystemReport::Edit {
            ops: vec![EditResult {
                op: EditKind::Create,
                path: path.into(),
                status: CommitState::Committed,
            }],
            files: Vec::new(),
            failed_at: None,
        },
    )?;
    let files = file_card(
        "files",
        FilesystemReport::Operations {
            ops: ["docs", "tools"]
                .map(|dir| FilesystemResult {
                    path: Some(dir.into()),
                    stats: FilesystemStats::List { entries: 2 },
                    status: FilesystemStatus::Ok,
                    continued: false,
                    capture_limit: false,
                    next_start_line: None,
                })
                .into(),
        },
    )?;
    f.store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?
        .timeline_mut()
        .extend([edit, files]);
    let buf = f.draw(48, 24);
    assert!(!buffer_all_text(&buf).contains("truncated.txt"));
    assert_eq!(
        f.link_click(locate(&buf, "deep/")?, KeyModifiers::CTRL),
        [StateEffect::OpenPath(PathLink::Exact(
            PathBuf::from(".").join(path)
        ))]
    );
    let docs = locate(&buf, "docs")?;
    assert_eq!(
        f.link_click(docs, KeyModifiers::CTRL),
        [StateEffect::OpenPath(PathLink::Exact(PathBuf::from(
            "./docs"
        )))]
    );
    f.click(docs);
    assert!(!buffer_all_text(&f.draw(48, 24)).contains("docs"));
    f.store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?
        .timeline_mut()
        .insert(1, file_card("add", FilesystemReport::WorkspaceAdded)?);
    let buf = f.draw(48, 24);
    let deep = locate(&buf, "deep/")?;
    assert!(!buf[deep].modifier.contains(Modifier::UNDERLINED));
    assert_eq!(f.link_click(deep, KeyModifiers::CTRL).len(), 0);
    Ok(())
}

fn locate(buf: &ratatui::buffer::Buffer, needle: &str) -> Result<(u16, u16)> {
    (0..buf.area.height)
        .find_map(|y| find_row_col(buf, y, needle).map(|x| (x, y)))
        .ok_or_else(|| format!("missing {needle} in {}", buffer_all_text(buf)).into())
}

fn copied(text: &str, dismiss: bool) -> Vec<StateEffect> {
    vec![StateEffect::CopyText {
        text: text.to_owned(),
        dismiss,
    }]
}

#[test]
fn code_keeps_tabs_indentation_blank_lines_and_soft_wraps() -> Result {
    let code = "\tlet x = \"abcdefghijklmnopqrstuvwxyz0123456789\";\n\n    end();";
    let mut f = Fixture::new(&format!("~~~rust\n{code}\n~~~"))?;
    let buf = f.draw(36, 24);
    assert!(buffer_all_text(&buf).contains('↪'));
    let (x, y) = locate(&buf, "let x")?;
    let (end, row) = locate(&buf, "end();")?;
    assert_eq!(f.drag((x - 4, y), (end + 5, row)), copied(code, false));
    assert_eq!(f.selected().as_deref(), Some(code));
    let (cx, cy) = locate(&buf, "Copy")?;
    assert_eq!(
        f.send(RawInput::mouse_left_down(cx, cy)),
        copied(code, false)
    );
    assert!(f.selected().is_none());
    Ok(())
}

#[test]
fn plain_text_tabs_align_with_pointer_and_copy_verbatim() -> Result {
    let mut f = Fixture::new("intro")?;
    f.store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?
        .timeline_mut()
        .push(TimelineItem::UserMessage {
            id: TimelineItemId::next(),
            text: "A\tbeta".to_owned(),
            run_id: None,
        });
    let buf = f.draw(100, 20);
    let (x, y) = locate(&buf, "A   beta")?;
    assert_eq!(f.drag((x + 4, y), (x + 7, y)), copied("beta", false));
    assert_eq!(f.drag((x, y), (x + 7, y)), copied("A\tbeta", false));
    Ok(())
}

#[test]
fn text_highlight_is_distinct_across_colors_and_clears_cleanly() -> Result {
    for (depth, bg, fg) in [
        (
            ColorDepth::TrueColor,
            Color::Rgb(135, 175, 255),
            Color::Rgb(11, 24, 44),
        ),
        (ColorDepth::Ansi256, Color::Indexed(111), Color::Indexed(16)),
    ] {
        let mut f = Fixture::new("left **bold** 中 `code` right")?;
        f.visual = VisualRuntime::with_seed_and_origin(9, f.now, depth);
        let before = f.draw(84, 20);
        let (start, y) = locate(&before, "bold")?;
        let (code, _) = locate(&before, "code")?;
        let end = code + 3;
        assert_ne!(before[(start, y)].fg, before[(code, y)].fg);
        f.send(RawInput::mouse_left_down(start, y));
        f.send(RawInput::mouse_left_drag(end, y));
        let dragging = f.draw(84, 20);
        f.send(RawInput::mouse_left_up(end, y));
        let released = f.draw(84, 20);
        for frame in [&dragging, &released] {
            // TestBackend receives one draw operation for a whole wide glyph.
            let mut x = start;
            while x <= end {
                let cell = &frame[(x, y)];
                assert_eq!((cell.bg, cell.fg), (bg, fg));
                x += u16::try_from(cell.symbol().width().max(1))?;
            }
            assert!(frame[(start, y)].modifier.contains(Modifier::BOLD));
            for x in [start - 1, end + 1] {
                assert_eq!(frame[(x, y)], before[(x, y)]);
            }
        }
        f.send(RawInput::key_press(KeyCode::Esc, KeyModifiers::NONE));
        let cleared = f.draw(84, 20);
        for x in start..=end {
            assert_eq!(cleared[(x, y)], before[(x, y)]);
        }
    }
    Ok(())
}

#[test]
fn backwards_selection_includes_whole_graphemes_and_survives_reflow() -> Result {
    let text = "中👩‍💻e\u{301}Z";
    let mut f = Fixture::new(&format!("lead {text} tail"))?;
    f.store.config.tui_config.input.copy_on_select = false;
    let buf = f.draw(82, 20);
    let (end, y) = locate(&buf, "Z tail")?;
    let (left, _) = locate(&buf, "中")?;
    f.send(RawInput::mouse_left_down(end, y));
    f.send(RawInput::mouse_left_drag(left + 1, y));
    let during = f.draw(82, 20);
    assert_ne!(during[(left, y)].bg, buf[(left, y)].bg);
    assert_eq!(during[(left - 1, y)].bg, buf[(left - 1, y)].bg);
    assert_eq!(f.send(RawInput::mouse_left_up(left + 1, y)).len(), 0);
    assert_eq!(f.selected().as_deref(), Some(text));
    let after = f.draw(120, 20);
    let (new_left, new_y) = locate(&after, "中")?;
    assert_eq!(after[(new_left, new_y)].bg, during[(left, y)].bg);
    assert_eq!(
        f.send(RawInput::key_press(KeyCode::Char('c'), KeyModifiers::CTRL)),
        copied(text, true)
    );
    assert_eq!(
        f.send(RawInput::key_press(KeyCode::Esc, KeyModifiers::NONE))
            .len(),
        0
    );
    assert!(f.selected().is_none());
    assert_eq!(
        f.send(RawInput::key_press(KeyCode::Char('c'), KeyModifiers::CTRL)),
        [StateEffect::RequestQuit]
    );
    Ok(())
}

#[test]
fn word_line_and_cross_block_selection_ignore_layout() -> Result {
    let text = "A **word** that wraps between several tokens and ends here.";
    let plain = text.replace("**", "");
    let mut f = Fixture::new(text)?;
    f.store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?
        .timeline_mut()
        .push(TimelineItem::UserMessage {
            id: TimelineItemId::next(),
            text: "next message".to_owned(),
            run_id: None,
        });
    let buf = f.draw(35, 22);
    let word = locate(&buf, "word")?;
    f.click(word);
    assert_eq!(f.selected(), None);
    f.click(word);
    assert_eq!(f.selected().as_deref(), Some("word"));
    f.click(word);
    assert_eq!(f.selected(), Some(plain.clone()));
    let start = locate(&buf, "A word")?;
    let (x, y) = locate(&buf, "next")?;
    assert_eq!(
        f.drag(start, (x + 3, y)),
        copied(&format!("{plain}\n\nnext"), false)
    );
    Ok(())
}

#[test]
fn clear_discards_the_whole_scrolled_draft_and_keeps_submitted_history() -> Result {
    for scene in [SceneState::Welcome, SceneState::Workspace] {
        let mut f = Fixture::new("message")?;
        f.store.ui_view.scene = scene;
        f.store.composer.history.push("sent".to_owned());
        f.send(RawInput::paste("长草稿\n".repeat(20)));
        f.send(RawInput::key_press(KeyCode::Up, KeyModifiers::NONE));
        let (x, y) = locate(&f.draw(96, 24), "长")?;
        f.send(RawInput::wheel_up(x, y));
        f.draw(96, 24);
        f.drag((x, y), (x + 3, y));
        assert!(f.store.ui_view.composer_scroll.is_some());
        assert_eq!(f.selected().as_deref(), Some("长草"));

        let clear = || RawInput::key_press(KeyCode::Char('u'), KeyModifiers::CTRL);
        assert_eq!(f.send(clear()).len(), 0);
        assert!(f.store.composer.buffer.is_empty());
        assert_eq!(f.store.composer.buffer.cursor_byte(), 0);
        assert!(f.selected().is_none());
        assert_eq!(f.store.ui_view.composer_scroll, None);
        assert!(!buffer_all_text(&f.draw(96, 24)).contains("长草稿"));

        f.send(RawInput::key_press(KeyCode::Char('/'), KeyModifiers::NONE));
        assert!(f.store.composer.completion.is_some());
        assert_eq!(f.send(clear()).len(), 0);
        assert!(f.store.composer.completion.is_none());
        f.send(RawInput::key_press(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(f.store.composer.buffer.as_str(), "sent");
    }
    Ok(())
}

#[test]
fn composer_wheel_scrolls_the_draft_and_keeps_copy_aligned() -> Result {
    let draft = (0..20)
        .map(|n| format!("draft-{n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    for scene in [SceneState::Welcome, SceneState::Workspace] {
        let mut f = Fixture::new("message")?;
        f.store.ui_view.scene = scene;
        assert_eq!(f.send(RawInput::paste(&draft)).len(), 0);
        let original = f.store.composer.clone();
        let bottom = f.draw(96, 24);
        let (x, y) = locate(&bottom, "draft-19")?;
        assert!(!buffer_row_text(&bottom, y).contains('┃'));
        let max = f.hits.scroll_extents().composer.ok_or("composer bounds")?;
        assert_eq!(f.hits.scroll_extents().composer_cursor_offset, max);
        assert!(max > 6);

        // Multiple ticks may arrive between two draws.
        for _ in 0..2 {
            assert_eq!(f.send(RawInput::wheel_up(x, y)).len(), 0);
        }
        assert_eq!(f.store.ui_view.composer_scroll, Some(max - 6));
        let middle = f.draw(96, 24);
        assert_eq!(locate(&middle, "draft-13")?, (x, y));
        assert_eq!(
            f.drag((x, y - 1), (x + 7, y)),
            copied("draft-12\ndraft-13", false)
        );

        for _ in 0..8 {
            f.send(RawInput::wheel_up(x, y));
        }
        let top = f.draw(96, 24);
        let (_, first) = locate(&top, "draft-00")?;
        assert!(!buffer_row_text(&top, first).contains(['┃', '│']));
        let revision = f.store.revision();
        f.send(RawInput::wheel_up(x, y));
        assert_eq!(f.store.revision(), revision);
        assert_eq!(f.selected().as_deref(), Some("draft-12\ndraft-13"));
        for _ in 0..8 {
            f.send(RawInput::wheel_down(x, y));
        }
        assert_eq!(locate(&f.draw(96, 24), "draft-19")?, (x, y));
        assert_eq!(f.store.ui_view.composer_scroll, None);
        assert_eq!(f.store.composer, original);
        assert_eq!(f.store.ui_view.timeline_scroll.offset, 0);

        f.send(RawInput::wheel_up(x, y));
        f.send(RawInput::key_press(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(f.store.ui_view.composer_scroll, None);
        f.send(RawInput::wheel_up(x, y));
        assert_eq!(f.send(RawInput::paste("\r\nmore")).len(), 0);
        assert_eq!(locate(&f.draw(96, 24), "more")?, (x, y));
        assert_eq!(f.store.composer.buffer.as_str(), format!("{draft}\nmore"));
    }
    Ok(())
}

#[test]
fn composer_wheel_starts_at_the_current_cursor_view_in_both_directions() -> Result {
    let mut f = Fixture::new("message")?;
    let draft = (0..20)
        .map(|n| format!("row-{n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    f.send(RawInput::paste(draft));
    for _ in 0..6 {
        f.send(RawInput::key_press(KeyCode::Up, KeyModifiers::NONE));
    }
    let (x, y) = locate(&f.draw(96, 24), "row-13")?;
    let cursor = f.store.composer.buffer.cursor_byte();
    f.send(RawInput::wheel_up(x, y));
    assert_eq!(locate(&f.draw(96, 24), "row-10")?, (x, y));
    f.send(RawInput::wheel_down(x, y));
    f.send(RawInput::wheel_down(x, y));
    assert_eq!(locate(&f.draw(96, 24), "row-16")?, (x, y));
    assert_eq!(f.store.composer.buffer.cursor_byte(), cursor);
    f.send(RawInput::key_press(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(locate(&f.draw(96, 24), "row-12")?, (x, y));
    Ok(())
}

#[test]
fn composer_wheel_uses_wrapped_rows_and_does_not_take_focus() -> Result {
    let mut f = Fixture::new(&"conversation\n".repeat(30))?;
    let mut config = f.input.config().clone();
    config.wheel_scroll_lines = 1;
    f.input.apply_config(config);
    f.store.ui_view.focus = FocusArea::Timeline;
    f.store.composer.buffer.set_text("short".into(), false);
    let short = f.draw(40, 16);
    let (x, y) = locate(&short, "short")?;
    assert!(!buffer_row_text(&short, y).contains('┃'));
    let revision = f.store.revision();
    f.send(RawInput::wheel_up(x, y));
    assert_eq!(f.store.revision(), revision);

    f.store
        .composer
        .buffer
        .set_text(format!("start{}end", "中".repeat(150)), false);
    let bottom = f.draw(40, 16);
    let max = f.hits.scroll_extents().composer.ok_or("composer bounds")?;
    assert!(max > 1);
    let (col, row) = locate(&bottom, "end")?;
    f.send(RawInput::wheel_up(col, row));
    assert_eq!(f.store.ui_view.composer_scroll, Some(max - 1));
    assert!(!buffer_row_text(&f.draw(40, 16), row).contains("end"));
    assert_eq!(f.store.ui_view.focus, FocusArea::Timeline);
    assert_eq!(f.store.ui_view.timeline_scroll.offset, 0);
    f.store.ui_view.focus = FocusArea::Composer;
    f.send(RawInput::key_press(KeyCode::Char('!'), KeyModifiers::NONE));
    assert_eq!(f.store.ui_view.composer_scroll, None);
    assert!(f.store.composer.buffer.as_str().ends_with("end!"));
    Ok(())
}

#[test]
fn composer_click_places_the_cursor_without_interfering_with_selection() -> Result {
    for scene in [SceneState::Welcome, SceneState::Workspace] {
        let mut f = Fixture::new("message")?;
        f.store.ui_view.scene = scene;
        f.store.ui_view.focus = FocusArea::Timeline;
        f.store
            .composer
            .buffer
            .set_text("one two three".into(), false);
        let (x, y) = locate(&f.draw(96, 24), "two")?;
        assert_eq!(f.send(RawInput::mouse_left_down(x, y)).len(), 0);
        assert_eq!(f.store.composer.buffer.cursor_byte(), 13);
        assert_eq!(f.send(RawInput::mouse_left_up(x, y)).len(), 0);
        assert_eq!(f.store.ui_view.focus, FocusArea::Composer);
        assert_eq!(f.store.composer.buffer.cursor_byte(), 4);
        let frame = f.draw(96, 24);
        assert_eq!(locate(&frame, "│two")?, (x, y));
        f.click((x, y));
        assert_eq!(f.selected().as_deref(), Some("two"));
        f.draw(96, 24);
        f.click((x, y));
        assert_eq!(f.selected().as_deref(), Some("one two three"));
        f.send(RawInput::key_press(KeyCode::Esc, KeyModifiers::NONE));
        let (end, _) = locate(&f.draw(96, 24), "three")?;
        assert_eq!(f.drag((end, y), (end + 4, y)), copied("three", false));
        assert_eq!(f.store.composer.buffer.cursor_byte(), 4);
        f.click((end, y));
        assert!(f.selected().is_none());
        f.send(RawInput::key_press(KeyCode::Char('!'), KeyModifiers::NONE));
        assert_eq!(f.store.composer.buffer.as_str(), "one two !three");
    }
    Ok(())
}

#[test]
fn composer_click_handles_blank_rows_margins_and_wide_graphemes() -> Result {
    let mut f = Fixture::new("message")?;
    let draft = "start\n\nA中👩‍💻e\u{301}Z\nlast";
    f.send(RawInput::paste(draft));
    let (x, y) = locate(&f.draw(90, 24), "A")?;
    for (col, row, expected) in [
        (0, y, "start\n\n"),
        (89, y - 2, "start"),
        (x, y - 1, "start\n"),
        (x + 1, y, "start\n\nA"),
        (x + 2, y, "start\n\nA中"),
        (x + 4, y, "start\n\nA中👩‍💻"),
        (x + 6, y, "start\n\nA中👩‍💻e\u{301}"),
    ] {
        f.store.composer.buffer.set_text(draft.into(), false);
        f.now += Duration::from_secs(1);
        f.draw(90, 24);
        f.click((col, row));
        assert_eq!(f.store.composer.buffer.cursor_byte(), expected.len());
    }
    f.send(RawInput::key_press(KeyCode::Char('!'), KeyModifiers::NONE));
    assert_eq!(
        f.store.composer.buffer.as_str(),
        "start\n\nA中👩‍💻e\u{301}!Z\nlast"
    );
    Ok(())
}

#[test]
fn clicking_a_scrolled_or_wrapped_row_keeps_it_in_place() -> Result {
    for scene in [SceneState::Welcome, SceneState::Workspace] {
        let mut f = Fixture::new("message")?;
        f.store.ui_view.scene = scene;
        let draft = (0..30)
            .map(|n| format!("draft-{n:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        f.send(RawInput::paste(&draft));
        let (x, y) = locate(&f.draw(96, 24), "draft-29")?;
        f.send(RawInput::wheel_up(x, y));
        let (col, row) = locate(&f.draw(96, 24), "draft-24")?;
        f.click((col + 6, row));
        assert_eq!(f.store.composer.buffer.cursor_byte(), 24 * 9 + 6);
        assert_eq!(locate(&f.draw(96, 24), "draft-│24")?, (col, row));
        f.send(RawInput::key_press(KeyCode::Char('!'), KeyModifiers::NONE));
        assert_eq!(locate(&f.draw(96, 24), "draft-!│24")?, (col, row));

        let wrapped = format!("{}target{}", "a".repeat(95), "b".repeat(22));
        f.store.composer.buffer.set_text(wrapped, false);
        let (col, row) = locate(&f.draw(48, 24), "targ")?;
        f.click((col + 2, row));
        assert_eq!(f.store.composer.buffer.cursor_byte(), 97);
        assert_eq!(locate(&f.draw(48, 24), "ta│rg")?, (col, row));
    }
    Ok(())
}

#[test]
fn clicking_after_a_pasted_tab_matches_its_rendered_position() -> Result {
    let mut f = Fixture::new("message")?;
    f.send(RawInput::paste("a\tbeta"));
    let (start, y) = locate(&f.draw(90, 24), "a   beta")?;
    let x = start + 4;
    assert_eq!(f.drag((start, y), (x + 3, y)), copied("a\tbeta", false));
    f.click((x, y));
    assert_eq!(f.store.composer.buffer.cursor_byte(), "a\t".len());
    assert_eq!(locate(&f.draw(90, 24), "│beta")?, (x, y));
    Ok(())
}

#[test]
fn composer_click_skips_shell_labels_and_accounts_for_hidden_file_markers() -> Result {
    let mut f = Fixture::new("message")?;
    f.send(RawInput::paste("!echo hello"));
    let (x, y) = locate(&f.draw(96, 24), "run shell: ")?;
    f.click((x, y));
    assert_eq!(f.store.composer.buffer.cursor_byte(), 1);
    let (x, y) = locate(&f.draw(96, 24), "hello")?;
    f.click((x, y));
    assert_eq!(f.store.composer.buffer.cursor_byte(), "!echo ".len());

    f.store.composer.buffer.set_text("see @src".into(), false);
    f.store.composer.completion = Some(CompletionState {
        trigger: CompletionTrigger::AtFile { anchor_byte: 4 },
        query: "src".into(),
        items: vec![CompletionItem::FilePath {
            relative_path: "src/你好 world.rs".into(),
            is_dir: false,
        }],
        selected: 0,
        scroll_offset: 0,
    });
    f.send(RawInput::key_press(KeyCode::Tab, KeyModifiers::NONE));
    let (x, y) = locate(&f.draw(96, 24), "world")?;
    f.click((x, y));
    assert_eq!(
        f.store.composer.buffer.cursor_byte(),
        "see @src/你好\\ ".len()
    );
    assert_eq!(locate(&f.draw(96, 24), "│world")?, (x, y));
    Ok(())
}

#[test]
fn composer_cursor_and_shell_prompt_are_excluded() -> Result {
    let mut f = Fixture::new("hello")?;
    for scene in [SceneState::Welcome, SceneState::Workspace] {
        f.store.ui_view.scene = scene;
        f.store
            .composer
            .buffer
            .set_text("!echo hello".to_owned(), false);
        let buf = f.draw(96, 24);
        let (x, y) = locate(&buf, "echo hello")?;
        assert_eq!(f.drag((x - 3, y), (x + 9, y)), copied("echo hello", false));
        assert_eq!(f.store.composer.buffer.as_str(), "!echo hello");
        f.send(RawInput::key_press(KeyCode::Esc, KeyModifiers::NONE));
    }
    Ok(())
}

#[test]
fn scrolling_into_history_stays_put_until_the_reader_returns_to_the_bottom() -> Result {
    let mut f = Fixture::new(&format!("{}history marker", "older\n\n".repeat(25)))?;
    let mut stream = ActiveStreamBuffer::new(RunId::new("live")?);
    stream.assistant_text = "answer begins".into();
    f.store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?
        .stream = Some(stream);
    let (x, y) = locate(&f.draw(80, 22), "history marker")?;
    f.send(RawInput::wheel_up(x, y));
    // A delta can arrive after the wheel event but before the very next draw.
    let append = |f: &mut Fixture, text: &str| -> Result {
        f.store
            .sessions
            .active_session_state_mut()
            .and_then(|ws| ws.stream.as_mut())
            .ok_or("stream")?
            .assistant_text
            .push_str(text);
        Ok(())
    };
    append(&mut f, &"中文折行".repeat(100))?;
    let marker = (x, y + 3);
    assert_eq!(locate(&f.draw(80, 22), "history marker")?, marker);
    append(&mut f, "\n\nmore text")?;
    assert_eq!(locate(&f.draw(80, 22), "history marker")?, marker);
    f.send(RawInput::wheel_down(x, y));
    assert_eq!(locate(&f.draw(80, 22), "history marker")?, (x, y));
    assert!(!f.store.ui_view.timeline_scroll.pinned_to_bottom);
    for _ in 0..10 {
        f.send(RawInput::wheel_down(x, y));
    }
    assert!(f.store.ui_view.timeline_scroll.pinned_to_bottom);
    append(&mut f, "\n\nlatest reply")?;
    locate(&f.draw(80, 22), "latest reply")?;
    Ok(())
}

#[test]
fn paging_in_a_live_answer_survives_growth_and_thinking_collapse() -> Result {
    use std::fmt::Write;

    let mut f = Fixture::new("old")?;
    f.send(RawInput::paste("draft"));
    let ws = f
        .store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?;
    let run_id = RunId::new("live")?;
    let trace = TraceContext::new()
        .with_session_id(ws.meta.session_id.clone())
        .with_run_id(run_id.clone());
    let mut stream = ActiveStreamBuffer::new(run_id);
    stream.thinking_text = "one\ntwo\nthree".into();
    for n in 0..40 {
        write!(stream.assistant_text, "line-{n:02}\n\n")?;
    }
    ws.stream = Some(stream);
    f.draw(80, 22);
    f.send(RawInput::key_press(KeyCode::PageUp, KeyModifiers::NONE));
    assert!(!f.store.ui_view.timeline_scroll.pinned_to_bottom);
    let marker = locate(&f.draw(80, 22), "line-30")?;
    for kind in [
        VelaEventKind::ModelTextDelta(ModelTextDelta {
            attempt: 1,
            delta: "more\n\ntext".into(),
        }),
        VelaEventKind::StepFinished(StepFinished {
            step_index: StepIndex::FIRST,
            has_tool_calls: false,
            usage: TokenUsage::default(),
            status: StepStatus::Complete,
        }),
    ] {
        let _ = StateHandler::new().handle_at(
            &mut f.store,
            StateEvent::CoreEvent(Box::new(VelaEvent {
                trace: trace.clone(),
                kind,
                delivery_class: EventDeliveryClass::default(),
            })),
            f.now,
        );
        assert_eq!(locate(&f.draw(80, 22), "line-30")?, marker);
    }
    f.send(RawInput::key_press(KeyCode::PageDown, KeyModifiers::NONE));
    locate(&f.draw(80, 22), "line-37")?;
    assert_eq!(f.store.ui_view.focus, FocusArea::Composer);
    assert_eq!(f.store.composer.buffer.as_str(), "draft");
    assert!(!f.store.ui_view.timeline_scroll.pinned_to_bottom);

    f.store.config.active_override.selected_model = Some(SelectedModel {
        provider: "mock".into(),
        model_id: "test".into(),
        thinking_effort: None,
        context_window: None,
    });
    f.send(RawInput::key_press(KeyCode::Enter, KeyModifiers::NONE));
    assert!(f.store.ui_view.timeline_scroll.pinned_to_bottom);
    locate(&f.draw(80, 22), "line-39")?;
    Ok(())
}

#[test]
fn selection_stays_on_visible_stream_while_it_grows() -> Result {
    let mut f = Fixture::new("old")?;
    let mut stream = ActiveStreamBuffer::new(RunId::new("live")?);
    stream.assistant_text = "first live words".to_owned();
    f.store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?
        .stream = Some(stream);
    let buf = f.draw(44, 14);
    let (x, y) = locate(&buf, "first live")?;
    f.send(RawInput::mouse_left_down(x, y));
    f.send(RawInput::mouse_left_drag(x + 9, y));
    f.store
        .sessions
        .active_session_state_mut()
        .and_then(|ws| ws.stream.as_mut())
        .ok_or("stream")?
        .assistant_text
        .push_str(&" and more".repeat(100));
    let during = f.draw(44, 14);
    assert_eq!(locate(&during, "first live")?, (x, y));
    assert_eq!(
        f.send(RawInput::mouse_left_up(x + 9, y)),
        copied("first live", false)
    );
    Ok(())
}

#[test]
fn cross_screen_drag_preserves_blocks_after_cache_eviction() -> Result {
    let mut f = Fixture::new("start")?;
    let ws = f
        .store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?;
    for n in 1..=12 {
        ws.timeline_mut().push(TimelineItem::UserMessage {
            id: TimelineItemId::next(),
            text: format!("row-{n:02}"),
            run_id: None,
        });
    }
    let buf = f.draw(120, 15);
    let (x, y) = locate(&buf, "row-12")?;
    f.send(RawInput::mouse_left_down(x + 5, y));
    f.send(RawInput::mouse_left_drag(x, 1));
    let mut first = None;
    for _ in 0..30 {
        f.send(RawInput::wheel_up(x, 1));
        let frame = f.draw(120, 15);
        f.send(RawInput::mouse_left_drag(x, 1));
        if let Ok(pos) = locate(&frame, "row-01") {
            first = Some(pos);
            break;
        }
    }
    let (left, top) = first.ok_or("first row")?;
    let expected = (1..=12)
        .map(|n| format!("row-{n:02}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    assert_eq!(
        f.send(RawInput::mouse_left_up(left, top)),
        copied(&expected, false)
    );
    Ok(())
}

#[test]
fn blank_rows_snap_to_the_inward_edge_in_both_directions() -> Result {
    let mut f = Fixture::new("alpha\n\nbravo")?;
    let buf = f.draw(84, 20);
    let (x, top) = locate(&buf, "alpha")?;
    let (_, bottom) = locate(&buf, "bravo")?;
    assert!(bottom > top + 1);
    for col in [0, x + 2, 83] {
        let gap = (col, top + 1);
        assert_eq!(f.drag(gap, (x + 2, top)), copied("pha", false));
        assert_eq!(f.drag(gap, (x + 2, bottom)), copied("bra", false));
        assert_eq!(f.drag((x + 2, top), gap), copied("pha", false));
        assert_eq!(f.drag((x + 2, bottom), gap), copied("bra", false));
        assert_eq!(
            f.drag((col, bottom + 3), (x, bottom)),
            copied("bravo", false)
        );
    }
    assert_eq!(f.drag((x, top), (0, top)), copied("a", false));
    assert_eq!(f.drag((0, bottom + 1), (83, bottom + 3)).len(), 0);
    assert!(f.selected().is_none());
    let gap = (x + 2, top + 1);
    f.click(gap);
    f.click(gap);
    assert!(f.selected().is_none());
    f.send(RawInput::mouse_left_down(gap.0, gap.1));
    f.send(RawInput::mouse_left_drag(x + 2, top));
    assert_eq!(f.selected().as_deref(), Some("pha"));
    f.send(RawInput::mouse_left_drag(x + 2, bottom));
    assert_eq!(f.selected().as_deref(), Some("bra"));
    assert_eq!(
        f.send(RawInput::mouse_left_up(x + 2, bottom)),
        copied("bra", false)
    );
    Ok(())
}

#[test]
fn dragging_from_a_code_frame_or_message_gap_skips_decorations() -> Result {
    let mut f = Fixture::new("~~~\n  abc\n~~~")?;
    f.store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?
        .timeline_mut()
        .push(TimelineItem::UserMessage {
            id: TimelineItemId::next(),
            text: "next".to_owned(),
            run_id: None,
        });
    let buf = f.draw(120, 20);
    let (code, row) = locate(&buf, "abc")?;
    let (x, y) = locate(&buf, "next")?;
    assert_eq!(
        f.drag((code + 2, row - 1), (code + 1, row)),
        copied("  ab", false)
    );
    assert_eq!(f.drag((0, row + 1), (code + 1, row)), copied("bc", false));
    assert_eq!(f.drag((119, y - 1), (x + 1, y)), copied("ne", false));
    assert_eq!(f.drag((0, y - 1), (code, row)), copied("abc", false));
    Ok(())
}

#[test]
fn escape_cancels_a_drag_and_suppresses_the_release() -> Result {
    let mut f = Fixture::new("never copy this")?;
    let buf = f.draw(80, 20);
    let (x, y) = locate(&buf, "never")?;
    f.send(RawInput::mouse_left_down(x, y));
    f.send(RawInput::mouse_left_drag(x + 4, y));
    assert_eq!(f.selected().as_deref(), Some("never"));
    f.send(RawInput::key_press(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(f.send(RawInput::mouse_left_up(x + 4, y)).len(), 0);
    assert_eq!(f.selected(), None);
    Ok(())
}

#[test]
fn large_paste_renders_compact_accent_chip_and_deletes_as_one_unit() -> Result {
    let mut f = Fixture::new("message")?;
    let large = "a".repeat(2929);
    for scene in [SceneState::Welcome, SceneState::Workspace] {
        f.store.ui_view.scene = scene;
        f.store.composer.buffer.clear();
        assert_eq!(f.send(RawInput::paste(&large)).len(), 0);
        f.visual.clear_key = f
            .input
            .clear_binding(&f.store.to_input_context(&HitMap::new()))
            .map(str::to_owned);
        let buf = f.draw(128, 24);
        let chip = "[Pasted Content 2929 chars]";
        let (x, y) = locate(&buf, chip)?;
        assert_eq!(buf[(x, y)].fg, Color::Rgb(138, 173, 244));
        assert!(buffer_row_text(&buf, 23).contains("Tips: ctrl+u Clear input"));

        f.click((x + 6, y));
        assert_eq!(f.store.composer.buffer.cursor_byte(), chip.len());
        f.send(RawInput::key_press(KeyCode::Backspace, KeyModifiers::NONE));
        assert!(f.store.composer.buffer.is_empty());
        assert!(!buffer_all_text(&f.draw(128, 24)).contains(chip));
    }
    Ok(())
}

#[test]
fn selection_skips_run_metrics_footer() -> Result {
    use vela_tui::state::{LlmRunStats, RunCompletionMetrics};

    let mut f = Fixture::new("answer line")?;
    let ws = f
        .store
        .sessions
        .active_session_state_mut()
        .ok_or("workspace")?;
    ws.timeline_mut().push(TimelineItem::RunMetrics {
        id: TimelineItemId::next(),
        run_id: RunId::new("run-sel")?,
        metrics: RunCompletionMetrics {
            total_duration_ms: 3_200,
            approval_wait_ms: 0,
            llm: LlmRunStats {
                tps_tokens: 160,
                tps_duration_ms: 2_000,
                ..LlmRunStats::default()
            },
        },
    });
    let buf = f.draw(100, 20);
    let (ax, ay) = locate(&buf, "answer line")?;
    let (mx, my) = locate(&buf, "80.0 tok/s")?;
    assert_eq!(f.drag((ax, ay), (mx + 9, my)), copied("answer line", false));
    Ok(())
}
