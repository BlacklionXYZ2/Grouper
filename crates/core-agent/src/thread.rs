//! Runs one subagent thread: the loop, its tools, approvals, `ask_orchestrator`,
//! messages from the user or orchestrator, and stopping. Used on devices and on the hub.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use core_protocol::{AgentEvent, Permission, ThreadSpec, ToolDef, DEFAULT_ASK_TIMEOUT_SECS};
use providers::{Message, Provider};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use crate::permission::check_call;
use crate::tools::Workspace;
use crate::{Ending, Gate, Hooks, LoopConfig, Tool, ToolOutput, run_loop};

/// How long `ask_orchestrator` waits when a [`ThreadSpec`] doesn't say otherwise.
pub const ASK_TIMEOUT: Duration = Duration::from_secs(DEFAULT_ASK_TIMEOUT_SECS);

/// What came back from an approval request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approved,
    /// The user said no, or the request was dropped (the thread stopped, the device left).
    Denied,
    /// Nobody answered within `secs`.
    TimedOut { secs: u64 },
}

/// "1 minute", "2 minutes", "1 second", "45 seconds".
pub fn approval_timeout_phrase(secs: u64) -> String {
    if secs > 0 && secs.is_multiple_of(60) {
        let n = secs / 60;
        format!("{n} minute{}", if n == 1 { "" } else { "s" })
    } else {
        let n = secs.max(1);
        format!("{n} second{}", if n == 1 { "" } else { "s" })
    }
}

/// The text after `Not run:` when an approval times out.
pub fn approval_timeout_reason(secs: u64) -> String {
    format!("no answer within {}", approval_timeout_phrase(secs))
}

/// What a thread needs from wherever it runs (a device connection, or the hub itself).
#[async_trait]
pub trait ThreadHost: Send + Sync + 'static {
    fn emit(&self, thread_id: &str, event: AgentEvent);
    /// Ask the user to approve a tool call. Resolves when they answer, or when the hub's
    /// approval timeout denies it.
    async fn approve(&self, thread_id: &str, tool: &str, input: &Value, reason: &str) -> ApprovalDecision;
    /// Send a question to the orchestrator; the answer arrives as a thread input from `orchestrator`.
    fn ask_orchestrator(&self, thread_id: &str, question: &str);
}

#[derive(Clone, Debug, PartialEq)]
pub struct ThreadResult {
    pub ok: bool,
    pub summary: String,
}

/// Handle for steering a running thread.
#[derive(Clone)]
pub struct ThreadControl {
    inbox: mpsc::UnboundedSender<(String, String)>,
    stop: Arc<watch::Sender<bool>>,
}

impl ThreadControl {
    /// `from` is `user` or `orchestrator`.
    pub fn send(&self, from: &str, text: &str) {
        let _ = self.inbox.send((from.to_string(), text.to_string()));
    }
    pub fn stop(&self) {
        let _ = self.stop.send(true);
    }
}

struct State {
    queue: Mutex<Vec<String>>,
    pending_asks: Mutex<VecDeque<(u64, oneshot::Sender<String>)>>,
    next_ask: AtomicU64,
}

/// Also what a retry of a denied call gets: the hub remembers denials per conversation
/// (until the user next speaks in it) and refuses a repeat without asking.
const DENIED: &str = "the user denied this call. Only the user can approve tool calls (the orchestrator can't), \
                      so don't retry it or ask anyone to allow it. Finish and report that it was declined, or do \
                      the task another way";

struct ThreadHooks {
    thread_id: String,
    permissions: std::collections::HashMap<String, Permission>,
    host: Arc<dyn ThreadHost>,
    state: Arc<State>,
    workspace: Arc<Workspace>,
}

#[async_trait]
impl Hooks for ThreadHooks {
    fn event(&self, event: AgentEvent) {
        self.host.emit(&self.thread_id, event);
    }
    async fn gate(&self, tool: &str, input: &mut Value) -> Gate {
        let level = self.permissions.get(tool).copied().unwrap_or_else(|| Permission::default_for(tool));
        // CLI agents never ask, so their safety arguments are set here, before anything
        // (the log, an approval request, the call) sees them.
        let Some(reason) = check_call(level, tool, input, &self.workspace) else {
            return Gate::Allow;
        };
        match self.host.approve(&self.thread_id, tool, input, &reason).await {
            ApprovalDecision::Approved => Gate::Allow,
            ApprovalDecision::Denied => Gate::Deny(DENIED.into()),
            ApprovalDecision::TimedOut { secs } => Gate::Deny(approval_timeout_reason(secs)),
        }
    }
    fn inbox(&self) -> Vec<String> {
        std::mem::take(&mut *self.state.queue.lock().unwrap())
    }
}

struct AskOrchestrator {
    thread_id: String,
    host: Arc<dyn ThreadHost>,
    state: Arc<State>,
    /// `None` waits until an answer arrives.
    timeout: Option<Duration>,
}

#[async_trait]
impl Tool for AskOrchestrator {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "ask_orchestrator".into(),
            description: "Ask the orchestrator for something you can't get here, such as information from \
                          another device or a decision. Waits for the answer. It can't approve tool calls: only \
                          the user can."
                .into(),
            input_schema: json!({"type": "object", "properties": {
                "question": {"type": "string"}
            }, "required": ["question"]}),
        }
    }
    async fn call(&self, input: Value) -> ToolOutput {
        let Some(q) = input.get("question").and_then(Value::as_str) else {
            return ToolOutput::err("missing question");
        };
        let (tx, rx) = oneshot::channel();
        let id = self.state.next_ask.fetch_add(1, Ordering::Relaxed);
        self.state.pending_asks.lock().unwrap().push_back((id, tx));
        self.host.ask_orchestrator(&self.thread_id, q);
        let answered = match self.timeout {
            Some(limit) => match tokio::time::timeout(limit, rx).await {
                Ok(Ok(answer)) => Ok(answer),
                _ => Err(()),
            },
            None => rx.await.map_err(|_| ()),
        };
        match answered {
            Ok(answer) => ToolOutput::ok(answer),
            Err(()) => {
                self.state.pending_asks.lock().unwrap().retain(|(pending, _)| *pending != id);
                ToolOutput::err("the orchestrator didn't answer in time")
            }
        }
    }
}

/// Start a thread. `tools` are the device's tools; `ask_orchestrator` and `update_plan`
/// are added here, so hub and device threads get the same ones.
/// `workspace` is the thread's folder: the permission gate uses it to keep CLI agents in it.
pub fn spawn_thread(
    spec: ThreadSpec,
    provider: Arc<dyn Provider>,
    mut tools: Vec<Arc<dyn Tool>>,
    host: Arc<dyn ThreadHost>,
    workspace: Arc<Workspace>,
) -> (ThreadControl, tokio::task::JoinHandle<ThreadResult>) {
    let (inbox_tx, mut inbox_rx) = mpsc::unbounded_channel::<(String, String)>();
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let state = Arc::new(State {
        queue: Mutex::new(Vec::new()),
        pending_asks: Mutex::new(VecDeque::new()),
        next_ask: AtomicU64::new(1),
    });

    // Route incoming messages: an orchestrator reply answers a pending ask, everything
    // else is added before the thread's next model call.
    let st = state.clone();
    tokio::spawn(async move {
        while let Some((from, text)) = inbox_rx.recv().await {
            if from == "orchestrator"
                && let Some((_, tx)) = st.pending_asks.lock().unwrap().pop_front()
            {
                let _ = tx.send(text);
                continue;
            }
            st.queue.lock().unwrap().push(format!("[Message from the {from}]\n{text}"));
        }
    });

    let ask_timeout = spec.ask_timeout_secs.map(Duration::from_secs);
    tools.push(Arc::new(AskOrchestrator {
        thread_id: spec.thread_id.clone(),
        host: host.clone(),
        state: state.clone(),
        timeout: ask_timeout,
    }));
    tools.push(Arc::new(crate::plan::UpdatePlan));
    let hooks = ThreadHooks {
        thread_id: spec.thread_id.clone(),
        permissions: spec.permissions.clone(),
        host: host.clone(),
        state,
        workspace,
    };
    let cfg = LoopConfig {
        provider_id: spec.provider_id.clone(),
        model: spec.model.clone(),
        system: spec.system.clone(),
        max_turns: spec.max_turns,
        max_tokens: 16_000,
        effort: None,
    };

    let handle = tokio::spawn(async move {
        let mut history = vec![Message::user_text(spec.brief.clone())];
        let run = run_loop(provider.as_ref(), &cfg, &tools, &mut history, &hooks);
        // `biased` so a stop that lands as an approval resolves still lets this loop
        // record that decision (the tool result) before the stop drops it.
        tokio::select! {
            biased;
            out = run => match out.ending {
                Ending::Done => ThreadResult { ok: true, summary: out.final_text },
                Ending::MaxTurns => ThreadResult {
                    ok: false,
                    summary: format!("Stopped after {} turns without finishing. Last message:\n{}", cfg.max_turns, out.final_text),
                },
                Ending::Refused => ThreadResult { ok: false, summary: "The model declined this task.".into() },
                Ending::Error(e) => ThreadResult { ok: false, summary: format!("Error: {e}") },
            },
            _ = stop_rx.wait_for(|s| *s) => ThreadResult { ok: false, summary: "Stopped.".into() },
        }
    });
    (ThreadControl { inbox: inbox_tx, stop: Arc::new(stop_tx) }, handle)
}

