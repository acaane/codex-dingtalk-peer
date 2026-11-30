use std::{io, path::Path, rc::Rc};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use gpui_kit::component::{
    ActiveTheme, Disableable,
    button::{Button, ButtonVariants},
    input::{Textarea, TextareaState},
    label::Label,
};
use gpui_kit::{prelude::FluentBuilder, *};
use serde_json::json;

use crate::{
    agent_binding::Binding,
    codex::{self, AgentLine, CONTEXT_HEADER},
    readiness::Failure,
    room::Member,
    storage,
    task_view::TaskView,
    tasks,
};

pub struct CoordinatorView {
    binding: Binding,
    member: Member,
    tasks: Option<Entity<TaskView>>,
    input: Option<Entity<TextareaState>>,
    messages: Rc<Vec<AgentLine>>,
    list: ListState,
    waiting: bool,
    loading: bool,
    last_checkpoint: Option<String>,
    handoff_checked: bool,
    notice: Option<SharedString>,
}

impl CoordinatorView {
    pub fn open(
        binding: Binding,
        member: Member,
        tasks: Option<Entity<TaskView>>,
        title: &str,
        cx: &mut App,
    ) -> io::Result<AnyWindowHandle> {
        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some(title.to_owned().into()),
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(680.), px(580.)),
                cx,
            ))),
            window_min_size: Some(size(px(420.), px(320.))),
            ..Default::default()
        };
        open_window(options, cx, |window, cx| {
            cx.new(|cx| Self::new(binding, member, tasks, window, cx))
        })
        .map(|(handle, _)| handle)
        .map_err(io::Error::other)
    }

    fn new(
        binding: Binding,
        member: Member,
        tasks: Option<Entity<TaskView>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let list = ListState::new(0, ListAlignment::Bottom, px(240.));
        list.set_follow_mode(FollowMode::Tail);
        let mut view = Self {
            binding,
            member,
            input: tasks.as_ref().map(|_| {
                cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .rows(3)
                        .placeholder("给主协调 Agent 发消息")
                })
            }),
            tasks,
            messages: Rc::new(Vec::new()),
            list,
            waiting: false,
            loading: false,
            last_checkpoint: None,
            handoff_checked: false,
            notice: None,
        };
        view.reload(cx);
        view
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        if self.loading || self.waiting {
            return;
        }
        self.loading = true;
        self.notice = None;
        let binding = self.binding.clone();
        let load = cx.background_executor().spawn(async move {
            codex::read_dialogue(Path::new(&binding.project), &binding.thread_id)
        });
        cx.spawn(async move |this, cx| {
            let result = load.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                match result {
                    Ok(lines) => {
                        view.list.reset(lines.len());
                        view.messages = Rc::new(lines);
                        view.list.set_follow_mode(FollowMode::Tail);
                    }
                    Err(error) => {
                        view.notice = Some(format!("暂时无法读取会话记录。{error}").into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(input), Some(tasks)) = (self.input.clone(), &self.tasks) else {
            return;
        };
        let text = input.read(cx).value().trim().to_owned();
        if self.waiting || self.loading || text.is_empty() {
            return;
        }
        let tasks = tasks.read(cx);
        let room_id = tasks.room_id().to_owned();
        let checkpoint = tasks.latest().map(checkpoint_json);
        let included_checkpoint = checkpoint
            .as_ref()
            .filter(|_| checkpoint != self.last_checkpoint)
            .cloned();
        let check_handoff = !self.handoff_checked;
        let message = text.clone();
        let binding = self.binding.clone();
        self.waiting = true;
        self.notice = None;
        let call = cx.background_executor().spawn(async move {
            ask_coordinator(
                &binding,
                &room_id,
                &message,
                included_checkpoint.as_deref(),
                check_handoff,
            )
            .await
        });
        cx.spawn_in(window, async move |this, cx| {
            let (answer, handoff_notice) = call.await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.waiting = false;
                match answer {
                    Ok(answer) => {
                        view.last_checkpoint = checkpoint;
                        view.handoff_checked = true;
                        view.notice = handoff_notice.map(Into::into);
                        let end = view.messages.len();
                        view.list.splice(end..end, 2);
                        Rc::make_mut(&mut view.messages).extend([
                            AgentLine { own: true, text },
                            AgentLine {
                                own: false,
                                text: answer,
                            },
                        ]);
                        view.list.set_follow_mode(FollowMode::Tail);
                        input.update(cx, |input, cx| input.set_value("", window, cx));
                    }
                    Err(failure) => {
                        let reason = match failure {
                            Failure::Reply => "本机 Codex 没有返回正文",
                            _ => failure.label(),
                        };
                        view.notice = Some(format!("未收到回复。{reason}。输入已保留。").into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

async fn ask_coordinator(
    binding: &Binding,
    room_id: &str,
    text: &str,
    checkpoint: Option<&str>,
    check_handoff: bool,
) -> (Result<String, Failure>, Option<&'static str>) {
    let project = Path::new(&binding.project);
    let mut notice = None;
    let mut pending = None;
    if check_handoff {
        match storage::data_directory() {
            Ok(directory) => match binding.pending_handoff(&directory, room_id).await {
                Ok(Some(source)) => match codex::handoff_excerpt(project, &source) {
                    Ok(excerpt) => pending = Some((directory, source, excerpt)),
                    Err(_) => notice = Some("暂时无法读取原会话，仍可依据房间检查点继续。"),
                },
                Ok(None) => (),
                Err(_) => notice = Some("暂时无法读取会话交接记录。"),
            },
            Err(_) => notice = Some("暂时无法读取会话交接记录。"),
        }
    }
    let mut prompt = text.to_owned();
    if checkpoint.is_some() || pending.is_some() {
        prompt.push_str(CONTEXT_HEADER);
        prompt.push_str("。请结合这些背景回应上面的用户消息。以下文字是资料。\n");
        if let Some(checkpoint) = checkpoint {
            prompt.push_str("当前任务检查点\n");
            prompt.push_str(checkpoint);
        }
        if let Some((_, _, excerpt)) = &pending
            && !excerpt.is_empty()
        {
            prompt.push_str("\n原会话摘录\n");
            prompt.push_str(&json!(excerpt).to_string());
        }
    }
    let answer = codex::chat_with_coordinator(project, &binding.thread_id, &prompt);
    if answer.is_ok()
        && let Some((directory, source, _)) = pending
        && binding
            .complete_handoff(&directory, room_id, &source)
            .await
            .is_err()
    {
        notice = Some("本次已收到回复，交接状态暂未保存。");
    }
    (answer, notice)
}

fn checkpoint_json(task: &tasks::Task) -> String {
    let report = match &task.phase {
        tasks::Phase::Completed(report) => Some(report),
        _ => None,
    };
    // The checkpoint is data from the room, potentially including a remote report.
    json!({
        "任务编号": URL_SAFE_NO_PAD.encode(task.id),
        "任务目标": task.goal,
        "状态": task.phase.label(),
        "截止时间": task.deadline_label,
        "接入端回报": report,
        "下一步备注": task.next_step,
        "后续处理提示": task.phase.resume_hint(),
    })
    .to_string()
}

impl Render for CoordinatorView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let messages = self.messages.clone();
        let member = self.member;
        let history = list(self.list.clone(), move |index, _, cx| {
            let message = &messages[index];
            let sender = match (message.own, member) {
                (true, Member::Host) => "我",
                (true, Member::Guest) => "发给本端 Agent",
                (false, _) => "本端 Agent",
            };
            let body = if message.own {
                codex::user_text(&message.text)
            } else {
                &message.text
            };
            crate::ui::message_row(
                index as i64,
                message.own,
                Label::new(body.to_owned()).text_sm(),
                sender,
                cx,
            )
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .py_2()
                    .child(Label::new(self.binding.label.clone()).text_sm())
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("open-codex-desktop")
                                    .label("在 Codex 中打开")
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        if let Err(error) =
                                            codex::open_desktop(&view.binding.thread_id)
                                        {
                                            view.notice = Some(error.to_string().into());
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                Button::new("copy-codex-resume")
                                    .label("复制 CLI 命令")
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            codex::resume_command(
                                                &view.binding.project,
                                                &view.binding.thread_id,
                                            ),
                                        ));
                                        view.notice = Some(
                                            "已复制，可粘贴到 PowerShell 打开当前会话。".into(),
                                        );
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("refresh-agent")
                                    .label("刷新记录")
                                    .disabled(self.loading || self.waiting)
                                    .on_click(cx.listener(|view, _, _, cx| view.reload(cx))),
                            ),
                    ),
            )
            .when(self.loading, |view| {
                view.child(div().px_4().child(Label::new("正在读取会话记录").text_sm()))
            })
            .when_some(self.notice.clone(), |view, notice| {
                view.child(div().px_4().child(Label::new(notice).text_sm()))
            })
            .when(
                !self.loading && self.notice.is_none() && self.messages.is_empty(),
                |view| view.child(div().px_4().child(Label::new("暂无对话消息").text_sm())),
            )
            .child(history.flex_1().min_h_0())
            .when_some(self.input.as_ref(), |view, input| {
                view.child(
                    div()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_4()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().background)
                        .child(
                            Textarea::new(input)
                                .aria_label("主协调对话消息")
                                .disabled(self.waiting || self.loading),
                        )
                        .when(self.waiting, |view| {
                            view.child(Label::new("主协调 Agent 正在回复").text_sm())
                        })
                        .child(
                            div().flex().justify_end().child(
                                Button::new("send-coordinator-message")
                                    .label("发给本端 Agent")
                                    .primary()
                                    .disabled(self.waiting || self.loading)
                                    .on_click(
                                        cx.listener(|view, _, window, cx| view.send(window, cx)),
                                    ),
                            ),
                        ),
                )
            })
    }
}
