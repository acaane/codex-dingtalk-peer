use std::{
    io,
    path::{Path, PathBuf},
};

use crate::{
    agent_binding::Binding, codex, coordinator_view::CoordinatorView, room::Member, storage,
};
use gpui_kit::component::{
    ActiveTheme, Disableable,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
    label::Label,
    menu::{ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem},
};
use gpui_kit::{prelude::FluentBuilder, *};

enum ProjectAction {
    Bind { list_after: bool },
    List,
}

struct SessionRename {
    id: String,
    title: Entity<InputState>,
    original: String,
    _subscription: Subscription,
}

pub struct AgentView {
    room_id: String,
    member: Member,
    saved: Option<Binding>,
    binding_loaded: bool,
    project: Option<PathBuf>,
    candidates: Vec<codex::Candidate>,
    rename: Option<SessionRename>,
    history: Option<(String, AnyWindowHandle)>,
    new_title: Option<Entity<InputState>>,
    status: Option<SharedString>,
    busy: bool,
}

impl AgentView {
    pub fn new(room_id: String, member: Member, cx: &mut Context<Self>) -> Self {
        cx.on_release(Self::close_history).detach();
        let load_id = room_id.clone();
        let load = cx.background_executor().spawn(async move {
            let directory = storage::data_directory()?;
            Binding::load(&directory, &load_id)
                .await
                .map_err(io::Error::other)
        });
        cx.spawn(async move |this, cx| {
            let result = load.await;
            let _ = this.update(cx, |view, cx| {
                view.busy = false;
                match result {
                    Ok(binding) => {
                        view.saved = binding;
                        view.binding_loaded = true;
                    }
                    Err(error) => view.status = Some(format!("读取本机绑定失败。{error}").into()),
                }
                cx.notify();
            });
        })
        .detach();
        Self {
            room_id,
            member,
            saved: None,
            binding_loaded: false,
            project: None,
            candidates: Vec::new(),
            rename: None,
            history: None,
            new_title: None,
            status: None,
            busy: true,
        }
    }

    pub fn binding(&self) -> Option<Option<&Binding>> {
        self.binding_loaded.then_some(self.saved.as_ref())
    }

    pub fn binding_notice(&self) -> Option<SharedString> {
        self.status.clone()
    }

    pub fn busy(&self) -> bool {
        self.busy
    }

    pub fn choose_project_and_bind(&mut self, cx: &mut Context<Self>) {
        self.choose_project(ProjectAction::Bind { list_after: false }, cx);
    }

    pub fn load_session_list(&mut self, cx: &mut Context<Self>) {
        if !self.busy
            && let Some(project) = self.list_project()
        {
            self.search(project, cx);
        }
    }

    fn list_project(&self) -> Option<PathBuf> {
        self.project
            .clone()
            .or_else(|| self.saved.as_ref().map(|row| PathBuf::from(&row.project)))
    }

    fn choose_project(&mut self, action: ProjectAction, cx: &mut Context<Self>) {
        let selection = cx.prompt_for_paths(PathPromptOptions {
            directories: true,
            files: false,
            multiple: false,
            prompt: Some("选择 Codex 会话使用的工程目录".into()),
        });
        self.busy = true;
        cx.spawn(async move |this, cx| {
            let selection = selection.await;
            let _ = this.update(cx, |view, cx| {
                view.busy = false;
                match selection {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            match action {
                                ProjectAction::Bind { list_after } => {
                                    view.bind_project(path, list_after, cx)
                                }
                                ProjectAction::List => view.search(path, cx),
                            }
                        }
                    }
                    Ok(Err(_)) => view.status = Some("无法打开工程目录选择器".into()),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn bind_project(&mut self, project: PathBuf, list_after: bool, cx: &mut Context<Self>) {
        self.project = None;
        self.candidates.clear();
        self.status = Some("正在准备本机协调会话".into());
        let room_id = self.room_id.clone();
        let pending = cx.background_executor().spawn(async move {
            let directory = storage::data_directory()?;
            Binding::ensure(&directory, &room_id, &project).await
        });
        self.update_binding(pending, list_after, cx);
    }

    fn name_coordinator(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(binding) = self.saved.as_ref() else {
            return;
        };
        let default_name = codex::coordinator_name(Path::new(&binding.project));
        self.new_title = Some(cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(default_name)
                .placeholder("例如：装车接口 · Java 联调")
        }));
        self.status = None;
        cx.notify();
    }

    fn replace_coordinator(&mut self, cx: &mut Context<Self>) {
        let Some(binding) = self.saved.clone().filter(|_| !self.busy) else {
            return;
        };
        let Some(input) = self.new_title.clone() else {
            return;
        };
        let Some(title) = self.valid_title(&input, cx) else {
            return;
        };
        self.status = Some("正在新建本机主协调 Agent".into());
        let room_id = self.room_id.clone();
        let pending = cx.background_executor().spawn(async move {
            binding
                .replace(&storage::data_directory()?, &room_id, title)
                .await
        });
        self.update_binding(pending, true, cx);
    }

    fn valid_title(
        &mut self,
        input: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let title = input.read(cx).value().trim().to_owned();
        if title.is_empty() || title.chars().count() > 80 {
            self.status = Some("请输入 1 至 80 字的会话名称。".into());
            cx.notify();
            return None;
        }
        Some(title)
    }

    fn search(&mut self, project: PathBuf, cx: &mut Context<Self>) {
        self.project = Some(project.clone());
        self.candidates.clear();
        self.busy = true;
        self.status = Some("正在查找该目录的 Codex 会话".into());
        let current = self.saved.as_ref().map(|binding| binding.thread_id.clone());
        let search = cx
            .background_executor()
            .spawn(async move { codex::project_sessions(&project, current.as_deref()) });
        cx.spawn(async move |this, cx| {
            let result = search.await;
            let _ = this.update(cx, |view, cx| {
                view.busy = false;
                view.status = match result {
                    Ok(candidates) if candidates.is_empty() => {
                        Some("该目录没有可绑定的会话。可通过「选择工程」创建协调会话。".into())
                    }
                    Ok(candidates) => {
                        view.candidates = candidates;
                        None
                    }
                    Err(error) => Some(format!("查找会话失败。{error}").into()),
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn start_rename(
        &mut self,
        candidate: &codex::Candidate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.rename.is_some() || self.new_title.is_some() {
            return;
        }
        let original = candidate.label();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(original.clone()));
        let subscription = cx.subscribe_in(&input, window, |view, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                view.finish_rename(cx);
            }
        });
        self.rename = Some(SessionRename {
            id: candidate.id.clone(),
            title: input.clone(),
            original,
            _subscription: subscription,
        });
        self.status = None;
        // Focus after rendering the editor and removing the popup's focus target.
        cx.on_next_frame(window, move |view, window, cx| {
            if view
                .rename
                .as_ref()
                .is_some_and(|rename| rename.title == input)
            {
                input.update(cx, |input, cx| {
                    input.focus(window, cx);
                    input.select_all(window, cx);
                });
            }
        });
        cx.notify();
    }

    fn finish_rename(&mut self, cx: &mut Context<Self>) {
        let (Some(rename), Some(project)) = (self.rename.take(), self.project.clone()) else {
            return;
        };
        cx.notify();
        let Some(title) = self.valid_title(&rename.title, cx) else {
            return;
        };
        if title == rename.original {
            return;
        }
        let id = rename.id;
        self.busy = true;
        self.status = None;
        let rename = cx.background_executor().spawn(async move {
            let directory = storage::data_directory()?;
            codex::rename_session(&project, &id, &title)?;
            let saved = Binding::rename_saved(&directory, &id, &title).await.is_ok();
            Ok::<_, io::Error>((id, title, saved))
        });
        cx.spawn(async move |this, cx| {
            let result = rename.await;
            let _ = this.update(cx, |view, cx| {
                view.busy = false;
                view.status = Some(match result {
                    Ok((id, title, saved)) => {
                        if let Some(candidate) = view.candidates.iter_mut().find(|row| row.id == id)
                        {
                            candidate.name = Some(title.clone());
                        }
                        if let Some(binding) = view.saved.as_mut().filter(|row| row.thread_id == id)
                        {
                            binding.label = title;
                        }
                        if saved {
                            "已保存会话名称".into()
                        } else {
                            "Codex 已改名，本机绑定的显示名称暂未保存。".into()
                        }
                    }
                    Err(error) => format!("无法改名。{error}").into(),
                });
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn close_history(&mut self, cx: &mut App) {
        if let Some((_, handle)) = self.history.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
    }

    fn confirm_delete(
        &mut self,
        candidate: &codex::Candidate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.rename.is_some() || self.new_title.is_some() {
            return;
        }
        let Some(project) = self.project.clone() else {
            return;
        };
        let id = candidate.id.clone();
        let label = candidate.label();
        let short_id = id.rsplit('-').next().unwrap_or(&id);
        let session = format!("{label} · {short_id}");
        let answer = window.prompt(
            PromptLevel::Warning,
            "要永久删除这个 Codex 会话吗？",
            Some(&format!("{session}\n删除后无法恢复会话和对话历史。")),
            &[PromptButton::cancel("取消"), PromptButton::new("永久删除")],
            cx,
        );
        self.busy = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = if answer.await == Ok(1) {
                let mut result = cx
                    .background_executor()
                    .spawn(Self::delete_candidate(project.clone(), id.clone()))
                    .await;
                if let Err(error) = &result
                    && error.kind() == io::ErrorKind::WouldBlock
                    && let Ok(answer) = this.update_in(cx, |_, window, cx| {
                        window.prompt(
                            PromptLevel::Warning,
                            "会话正在使用",
                            Some(&format!(
                                "{session}\n{error}\n解除占用后，点「继续删除」永久删除这条会话。"
                            )),
                            &[PromptButton::cancel("取消"), PromptButton::new("继续删除")],
                            cx,
                        )
                    })
                    && answer.await == Ok(1)
                {
                    result = cx
                        .background_executor()
                        .spawn(Self::delete_candidate(project, id.clone()))
                        .await;
                }
                Some(result)
            } else {
                None
            };
            let _ = this.update_in(cx, |view, _, cx| {
                view.busy = false;
                match result {
                    Some(Ok(())) => {
                        view.candidates.retain(|row| row.id != id);
                        if view
                            .history
                            .as_ref()
                            .is_some_and(|(thread, _)| thread == &id)
                        {
                            view.close_history(cx);
                        }
                        view.status = Some("已删除 Codex 会话".into());
                    }
                    Some(Err(error)) => view.status = Some(format!("无法删除会话。{error}").into()),
                    None => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    async fn delete_candidate(project: PathBuf, id: String) -> io::Result<()> {
        let directory = storage::data_directory()?;
        // Recheck saved bindings before both the first attempt and a retry.
        if Binding::is_bound(&directory, &id)
            .await
            .map_err(io::Error::other)?
        {
            return Err(io::Error::other(
                "该会话仍绑定在联调房间中，请先在对应房间换绑。",
            ));
        }
        codex::delete_session(&project, &id)
    }

    fn open_history(&mut self, candidate: &codex::Candidate, cx: &mut Context<Self>) {
        if let Some((id, handle)) = &self.history
            && id == &candidate.id
            && handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
        {
            return;
        }
        let Some(project) = self.project.as_ref() else {
            return;
        };
        let binding = Binding {
            project: project.to_string_lossy().into_owned(),
            thread_id: candidate.id.clone(),
            label: candidate.label(),
        };
        self.close_history(cx);
        match CoordinatorView::open(binding, self.member, None, "会话历史", cx) {
            Ok(handle) => self.history = Some((candidate.id.clone(), handle)),
            Err(error) => self.status = Some(format!("无法打开会话历史。{error}").into()),
        }
        cx.notify();
    }

    fn session_menu(
        &self,
        candidate: &codex::Candidate,
        cx: &Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + use<> {
        let view = cx.weak_entity();
        let candidate = candidate.clone();
        move |menu, _, cx| {
            let state = view.upgrade();
            let disabled = state.as_ref().is_none_or(|view| {
                let view = view.read(cx);
                view.busy || view.rename.is_some() || view.new_title.is_some()
            });
            let current = state
                .as_ref()
                .and_then(|view| view.read(cx).saved.as_ref())
                .is_some_and(|binding| binding.thread_id == candidate.id);
            let (rename_view, rename) = (view.clone(), candidate.clone());
            let (history_view, history) = (view.clone(), candidate.clone());
            let (open_view, id) = (view.clone(), candidate.id.clone());
            let (delete_view, delete) = (view.clone(), candidate.clone());
            menu.item(PopupMenuItem::new("重命名").disabled(disabled).on_click(
                move |_, window, cx| {
                    let _ =
                        rename_view.update(cx, |view, cx| view.start_rename(&rename, window, cx));
                },
            ))
            .item(
                PopupMenuItem::new("查看历史对话")
                    .disabled(disabled)
                    .on_click(move |_, _, cx| {
                        let _ = history_view.update(cx, |view, cx| view.open_history(&history, cx));
                    }),
            )
            .item(
                PopupMenuItem::new("在 Codex 中打开")
                    .disabled(disabled)
                    .on_click(move |_, _, cx| {
                        if let Err(error) = codex::open_desktop(&id) {
                            let _ = open_view.update(cx, |view, cx| {
                                view.status = Some(error.to_string().into());
                                cx.notify();
                            });
                        }
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new("删除会话")
                    .disabled(disabled || current)
                    .on_click(move |_, window, cx| {
                        let _ = delete_view.update(cx, |_, cx| {
                            // The menu restores its previous focus when it closes.
                            cx.on_next_frame(window, {
                                let delete = delete.clone();
                                move |view, window, cx| view.confirm_delete(&delete, window, cx)
                            });
                        });
                    }),
            )
        }
    }

    fn session_row(
        &self,
        candidate: &codex::Candidate,
        index: usize,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let current = self
            .saved
            .as_ref()
            .is_some_and(|binding| binding.thread_id == candidate.id);
        let locked = self.busy || self.new_title.is_some() || self.rename.is_some();
        let title = candidate.label();
        let id = candidate.id.rsplit('-').next().unwrap_or(&candidate.id);
        let heading = match &self.rename {
            Some(rename) if rename.id == candidate.id => div()
                .id("edit-session-title")
                .on_mouse_down_out(cx.listener(|view, _, _, cx| view.finish_rename(cx)))
                .child(Input::new(&rename.title).aria_label("会话名称"))
                .into_any_element(),
            _ => div()
                .id("session-title")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener({
                        let candidate = candidate.clone();
                        move |view, event: &MouseDownEvent, window, cx| {
                            if event.click_count == 2 {
                                view.start_rename(&candidate, window, cx);
                            }
                        }
                    }),
                )
                .child(Label::new(title).text_sm())
                .into_any_element(),
        };
        let bind = candidate.clone();
        div()
            .id(SharedString::from(candidate.id.clone()))
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .border_1()
            .border_color(cx.theme().border)
            .rounded_md()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(heading))
                    .child(
                        Button::new(("session-actions", index))
                            .label("···")
                            .tooltip("会话操作")
                            .disabled(locked)
                            .dropdown_menu_with_anchor(
                                Anchor::TopRight,
                                self.session_menu(candidate, cx),
                            ),
                    )
                    .child(
                        Button::new(("bind-codex-session", index))
                            .label(if current {
                                "当前绑定"
                            } else {
                                "绑定会话"
                            })
                            .disabled(current || locked)
                            .on_click(cx.listener(move |view, _, _, cx| view.bind(&bind, cx))),
                    ),
            )
            .child(
                Label::new(match candidate.updated() {
                    Some(time) => format!("最近活动 {time} · {id}"),
                    None => id.to_owned(),
                })
                .text_xs(),
            )
            .context_menu(self.session_menu(candidate, cx))
    }

    fn bind(&mut self, candidate: &codex::Candidate, cx: &mut Context<Self>) {
        if self.busy || self.rename.is_some() {
            return;
        }
        let Some(project) = &self.project else {
            return;
        };
        let binding = Binding {
            project: project.to_string_lossy().into_owned(),
            thread_id: candidate.id.clone(),
            label: candidate.label(),
        };
        self.status = Some("正在保存本机绑定".into());
        let room_id = self.room_id.clone();
        let save = cx.background_executor().spawn(async move {
            let directory = storage::data_directory()?;
            binding
                .save(&directory, &room_id)
                .await
                .map_err(io::Error::other)?;
            Ok::<_, io::Error>(binding)
        });
        self.update_binding(save, true, cx);
    }

    fn update_binding(
        &mut self,
        save: Task<io::Result<Binding>>,
        list_after: bool,
        cx: &mut Context<Self>,
    ) {
        self.busy = true;
        cx.spawn(async move |this, cx| {
            let result = save.await;
            let _ = this.update(cx, |view, cx| {
                view.busy = false;
                match result {
                    Ok(binding) => {
                        view.saved = Some(binding);
                        view.binding_loaded = true;
                        view.project = None;
                        view.candidates.clear();
                        view.new_title = None;
                        view.status = None;
                        if list_after {
                            view.load_session_list(cx);
                        }
                    }
                    Err(error) => view.status = Some(format!("绑定失败。{error}").into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for AgentView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let choosing = self.busy || self.new_title.is_some() || self.rename.is_some();
        div()
            .id("codex-binding")
            .size_full()
            .overflow_y_scroll()
            .p_5()
            .flex()
            .flex_col()
            .gap_3()
            .when_some(self.saved.as_ref(), |panel, binding| {
                panel
                    .child(Label::new(format!("已绑定 {}", binding.label)).text_sm())
                    .child(Label::new(binding.project.clone()).text_sm())
                    .child(Label::new(format!("会话 ID {}", binding.thread_id)).text_sm())
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .when(
                        self.member == Member::Host && self.saved.is_some(),
                        |actions| {
                            actions.child(
                                Button::new("replace-coordinator")
                                    .label("新建主协调 Agent")
                                    .primary()
                                    .disabled(choosing)
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.name_coordinator(window, cx)
                                    })),
                            )
                        },
                    )
                    .child(
                        Button::new("choose-project")
                            .label("选择工程")
                            .primary()
                            .disabled(choosing)
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.choose_project(ProjectAction::Bind { list_after: true }, cx)
                            })),
                    )
                    .child(
                        Button::new("session-list")
                            .label("会话列表")
                            .disabled(choosing)
                            .on_click(cx.listener(|view, _, _, cx| {
                                if view.list_project().is_some() {
                                    view.load_session_list(cx);
                                } else {
                                    view.choose_project(ProjectAction::List, cx);
                                }
                            })),
                    ),
            )
            .when_some(self.new_title.as_ref(), |panel, input| {
                panel.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div().flex_1().min_w(px(150.)).child(
                                Input::new(input)
                                    .aria_label("新会话名称")
                                    .disabled(self.busy),
                            ),
                        )
                        .child(
                            Button::new("create-named-coordinator")
                                .label("创建并绑定")
                                .primary()
                                .disabled(self.busy)
                                .on_click(
                                    cx.listener(|view, _, _, cx| view.replace_coordinator(cx)),
                                ),
                        )
                        .child(
                            Button::new("cancel-named-coordinator")
                                .label("取消新建")
                                .disabled(self.busy)
                                .on_click(cx.listener(|view, _, _, cx| {
                                    view.new_title = None;
                                    view.status = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when_some(
                self.project.as_ref().filter(|path| {
                    self.saved
                        .as_ref()
                        .is_none_or(|saved| Path::new(&saved.project) != *path)
                }),
                |panel, project| {
                    panel.child(Label::new(format!("查找目录 {}", project.display())).text_sm())
                },
            )
            .when_some(self.status.clone(), |panel, state| {
                panel.child(Label::new(state).text_sm())
            })
            .children(
                self.candidates
                    .iter()
                    .enumerate()
                    .map(|(index, candidate)| self.session_row(candidate, index, cx)),
            )
    }
}
