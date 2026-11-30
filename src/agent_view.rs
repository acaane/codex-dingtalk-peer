use std::{
    io,
    path::{Path, PathBuf},
};

use crate::{agent_binding::Binding, codex, room::Member, storage};
use gpui_kit::component::{
    ActiveTheme, Disableable,
    button::{Button, ButtonVariants},
    input::{Input, InputState},
    label::Label,
};
use gpui_kit::{prelude::FluentBuilder, *};

enum ProjectAction {
    Bind,
    List,
}

struct SessionPreview {
    id: String,
    title: Entity<InputState>,
    lines: Vec<String>,
}

pub struct AgentView {
    room_id: String,
    member: Member,
    saved: Option<Binding>,
    binding_loaded: bool,
    project: Option<PathBuf>,
    candidates: Vec<codex::Candidate>,
    preview: Option<SessionPreview>,
    new_title: Option<Entity<InputState>>,
    status: Option<SharedString>,
    busy: bool,
}

impl AgentView {
    pub fn new(room_id: String, member: Member, cx: &mut Context<Self>) -> Self {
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
            preview: None,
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
        self.choose_project(ProjectAction::Bind, cx);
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
                                ProjectAction::Bind => view.bind_project(path, cx),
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

    fn bind_project(&mut self, project: PathBuf, cx: &mut Context<Self>) {
        self.project = None;
        self.candidates.clear();
        self.preview = None;
        self.status = Some("正在准备本机协调会话".into());
        let room_id = self.room_id.clone();
        let pending = cx.background_executor().spawn(async move {
            let directory = storage::data_directory()?;
            Binding::ensure(&directory, &room_id, &project).await
        });
        self.update_binding(pending, cx);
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
        self.project = None;
        self.candidates.clear();
        self.preview = None;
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
        self.update_binding(pending, cx);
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
        self.preview = None;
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

    fn preview_session(
        &mut self,
        candidate: &codex::Candidate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .preview
            .as_ref()
            .is_some_and(|row| row.id == candidate.id)
        {
            self.preview = None;
            self.status = None;
            cx.notify();
            return;
        }
        let Some(project) = self.project.clone() else {
            return;
        };
        self.preview = None;
        self.busy = true;
        self.status = Some("正在读取会话预览".into());
        let id = candidate.id.clone();
        let name = candidate.name.clone().unwrap_or_default();
        let read_id = id.clone();
        let read = cx
            .background_executor()
            .spawn(async move { codex::dialogue_preview(&project, &read_id) });
        cx.spawn_in(window, async move |this, cx| {
            let result = read.await;
            let _ = this.update_in(cx, |view, window, cx| {
                let (lines, status) = match result {
                    Ok(lines) if lines.is_empty() => (vec!["暂无对话消息".into()], None),
                    Ok(lines) => (lines, None),
                    Err(error) => (
                        Vec::new(),
                        Some(format!("无法读取会话预览。{error}").into()),
                    ),
                };
                view.busy = false;
                view.status = status;
                view.preview = Some(SessionPreview {
                    id,
                    title: cx.new(|cx| {
                        InputState::new(window, cx)
                            .default_value(name)
                            .placeholder("例如：装车接口 · Java 联调")
                    }),
                    lines,
                });
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn rename_preview(&mut self, cx: &mut Context<Self>) {
        let (Some(preview), Some(project)) = (&self.preview, &self.project) else {
            return;
        };
        let id = preview.id.clone();
        let project = project.clone();
        let input = preview.title.clone();
        let Some(title) = self.valid_title(&input, cx) else {
            return;
        };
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

    fn bind(&mut self, candidate: &codex::Candidate, cx: &mut Context<Self>) {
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
        self.update_binding(save, cx);
    }

    fn update_binding(&mut self, save: Task<io::Result<Binding>>, cx: &mut Context<Self>) {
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
                        view.preview = None;
                        view.new_title = None;
                        view.status = None;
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
        let project = self.project.clone();
        let choosing = self.busy || self.new_title.is_some();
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
                            .on_click(
                                cx.listener(|view, _, _, cx| view.choose_project_and_bind(cx)),
                            ),
                    )
                    .child(
                        Button::new("choose-existing-session")
                            .label("选择已有会话")
                            .disabled(choosing)
                            .on_click(cx.listener(|view, _, _, cx| {
                                if let Some(saved) =
                                    view.saved.as_ref().filter(|_| view.member == Member::Host)
                                {
                                    view.search(PathBuf::from(&saved.project), cx);
                                } else {
                                    view.choose_project(ProjectAction::List, cx);
                                }
                            })),
                    )
                    .when_some(project, |actions, project| {
                        actions.child(
                            Button::new("refresh-project-sessions")
                                .label("刷新会话")
                                .disabled(self.busy)
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.search(project.clone(), cx)
                                })),
                        )
                    }),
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
                    .cloned()
                    .enumerate()
                    .map(|(index, candidate)| {
                        let id = candidate.id.rsplit('-').next().unwrap_or(&candidate.id);
                        let current = self
                            .saved
                            .as_ref()
                            .is_some_and(|row| row.thread_id == candidate.id);
                        let title = candidate.label();
                        let first_message = candidate.first_message().filter(|text| *text != title);
                        let preview = self.preview.as_ref().filter(|row| row.id == candidate.id);
                        let preview_candidate = candidate.clone();
                        div()
                            .id(("codex-candidate", index))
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
                                    .child(
                                        div().flex_1().min_w_0().child(Label::new(title).text_sm()),
                                    )
                                    .child(
                                        Button::new(("preview-codex-session", index))
                                            .label(if preview.is_some() {
                                                "收起预览"
                                            } else {
                                                "预览"
                                            })
                                            .disabled(self.busy)
                                            .on_click(cx.listener(move |view, _, window, cx| {
                                                view.preview_session(
                                                    &preview_candidate,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new(("bind-codex-session", index))
                                            .label(if current {
                                                "当前绑定"
                                            } else {
                                                "绑定会话"
                                            })
                                            .disabled(current || self.busy)
                                            .on_click(cx.listener({
                                                let candidate = candidate.clone();
                                                move |view, _, _, cx| view.bind(&candidate, cx)
                                            })),
                                    ),
                            )
                            .child(
                                Label::new(match candidate.updated() {
                                    Some(time) => format!("最近活动 {time} · {id}"),
                                    None => id.to_owned(),
                                })
                                .text_xs(),
                            )
                            .when_some(first_message, |row, first| {
                                row.child(Label::new(format!("首条消息 · {first}")).text_sm())
                            })
                            .when_some(preview, |row, preview| {
                                row.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex()
                                                .gap_2()
                                                .child(
                                                    div().flex_1().child(
                                                        Input::new(&preview.title)
                                                            .aria_label("会话名称")
                                                            .disabled(self.busy),
                                                    ),
                                                )
                                                .child(
                                                    Button::new("rename-preview-session")
                                                        .label("保存名称")
                                                        .disabled(self.busy)
                                                        .on_click(cx.listener(|view, _, _, cx| {
                                                            view.rename_preview(cx)
                                                        })),
                                                )
                                                .child(
                                                    Button::new("open-preview-session")
                                                        .label("在 Codex 中打开")
                                                        .on_click(cx.listener({
                                                            let id = preview.id.clone();
                                                            move |view, _, _, cx| {
                                                                if let Err(error) =
                                                                    codex::open_desktop(&id)
                                                                {
                                                                    view.status = Some(
                                                                        error.to_string().into(),
                                                                    );
                                                                    cx.notify();
                                                                }
                                                            }
                                                        })),
                                                ),
                                        )
                                        .children(preview.lines.iter().enumerate().map(
                                            |(index, line)| {
                                                Label::new(line.clone())
                                                    .id(("session-excerpt", index))
                                                    .text_sm()
                                            },
                                        )),
                                )
                            })
                    }),
            )
    }
}
