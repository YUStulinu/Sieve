//! sieve: the command line. Accounts and one-off runs, and the commands the evaluation harness uses
//! (they run exactly the code the daemon runs, on JSON lines instead of a mailbox).

use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sieve_core::config::{Config, data_dir};
use sieve_core::drafts::{self, DraftOptions};
use sieve_core::llm::{LlamaServer, Model};
use sieve_core::model::{Category, FollowUp, Triage};
use sieve_core::store::{Account, Store};
use sieve_core::triage::{self, TriagePrompt};
use sieve_core::{followup, imap_sync, style, summary};
use sieved::jsonl::{self, Record};
use sieved::{api, daemon};

#[derive(Parser)]
#[command(name = "sieve", about = "Sieve: local inbox triage")]
struct Cli {
    /// The llama.cpp server (default: from config.json)
    #[arg(long, global = true)]
    url: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Adds a mail account; the password is read from standard input (or SIEVE_PASSWORD) and kept
    /// in the system's credential store.
    AddAccount {
        #[arg(long)]
        name: String,
        #[arg(long)]
        email: String,
        #[arg(long)]
        imap_host: String,
        #[arg(long, default_value_t = 993)]
        imap_port: u16,
        #[arg(long, default_value = "tls")]
        imap_security: String,
        #[arg(long)]
        smtp_host: String,
        #[arg(long, default_value_t = 587)]
        smtp_port: u16,
        #[arg(long, default_value = "starttls")]
        smtp_security: String,
        /// Login name (default: the email address)
        #[arg(long)]
        username: Option<String>,
    },
    /// Lists the accounts.
    Accounts,
    /// One round of what the daemon does: sync, triage, follow-ups, summaries.
    Once,
    /// The triaged inbox, newest first.
    Inbox {
        /// reply_today, informative, newsletter or invoice
        #[arg(long)]
        category: Option<String>,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// JSON instead of a table (for scripts and AI agents).
        #[arg(long)]
        json: bool,
    },
    /// One message with its thread, the thread's summary, its triage and any drafts (JSON).
    Show { id: i64 },
    /// Full-text search over all synced mail (JSON).
    Search {
        query: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Messages you sent that are still waiting for an answer (JSON).
    Followups {
        /// waiting, replied or dismissed (default: all)
        #[arg(long)]
        status: Option<String>,
    },
    /// How many messages are in each pile, and how many follow-ups are due (JSON).
    Status,
    /// Syncs every account over IMAP, with no model: new mail is stored, answered follow-ups close.
    /// For agents that do the reading themselves (untriaged, triage --file).
    Sync,
    /// Incoming messages not triaged yet, newest first (JSON): each with the text the triage model
    /// would read, plus the triage instructions once.
    Untriaged {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Stores triage decisions made outside the model: a JSON file [{"id", "category", "reason"}].
    Triage {
        #[arg(long)]
        file: PathBuf,
    },
    /// Sent messages not yet checked for follow-ups (JSON), each with the text the follow-up model
    /// would read, plus the instructions once. Messages older than 30 days are marked checked.
    Outgoing {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Stores follow-up decisions made outside the model: a JSON file
    /// [{"id", "expects_reply", "waiting_on", "what"}].
    Followup {
        #[arg(long)]
        file: PathBuf,
    },
    /// Triage of JSON-lines messages (evaluation).
    Classify {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// A system prompt file instead of the built-in one.
        #[arg(long)]
        system: Option<PathBuf>,
        /// Category first, reason after (no thinking first).
        #[arg(long)]
        no_reason_first: bool,
        /// No header facts (List-Unsubscribe, automated sender, attachments, Cc).
        #[arg(long)]
        no_hints: bool,
        #[arg(long, default_value_t = 1500)]
        body_chars: usize,
        /// The variant's name, written with each prediction.
        #[arg(long, default_value = "default")]
        name: String,
    },
    /// Drafts for messages whose real replies are known (evaluation of the style).
    DraftEval {
        /// {"incoming": record, "reply": record} per line
        #[arg(long)]
        input: PathBuf,
        /// The owner's other sent messages: the style and the examples come from these.
        #[arg(long)]
        sent: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        owner: String,
        #[arg(long)]
        no_style: bool,
        #[arg(long, default_value_t = 3)]
        examples: usize,
    },
    /// Follow-up detection on sent messages (evaluation).
    FollowupEval {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// Ask the model about every message, without the regex screen.
        #[arg(long)]
        no_screen: bool,
    },
    /// Summaries of threads (records grouped by "thread") (evaluation).
    SummarizeEval {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
    /// Your labelled messages as JSON lines (for the evaluation).
    ExportLabels {
        #[arg(long)]
        output: PathBuf,
    },
}

/// The daemon's database. Reading commands refuse to create an empty one where none exists.
fn open_store(dir: &std::path::Path) -> Result<Store> {
    let db = dir.join("sieve.db");
    if !db.exists() {
        bail!("no mail synced yet in {}: add an account (sieve add-account) and start sieved", dir.display());
    }
    Store::open(&db)
}

fn model(url: &Option<String>, cfg: &Config) -> Arc<LlamaServer> {
    let u = url.clone().unwrap_or_else(|| cfg.llm.url());
    let name = std::env::var("SIEVE_MODEL_NAME").unwrap_or_else(|_| cfg.llm.model_name());
    Arc::new(LlamaServer::new(&u, &name))
}

#[derive(Serialize)]
struct Prediction {
    id: String,
    label: Option<String>,
    predicted: Category,
    reason: String,
    ms: u64,
    model: String,
    variant: String,
}

#[derive(Deserialize)]
struct AgentTriage {
    id: i64,
    category: String,
    #[serde(default)]
    reason: String,
}

#[derive(Deserialize)]
struct AgentFollowup {
    id: i64,
    expects_reply: bool,
    #[serde(default)]
    waiting_on: String,
    #[serde(default)]
    what: String,
}

#[derive(Deserialize)]
struct DraftCase {
    incoming: Record,
    reply: Record,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .init();
    let cli = Cli::parse();
    let dir = data_dir();
    let cfg = Config::load(&dir)?;
    match cli.cmd {
        Cmd::AddAccount { name, email, imap_host, imap_port, imap_security, smtp_host, smtp_port, smtp_security, username } => {
            let password = match std::env::var("SIEVE_PASSWORD") {
                Ok(p) => p,
                Err(_) => {
                    use std::io::IsTerminal;
                    let mut s = String::new();
                    if std::io::stdin().is_terminal() {
                        eprint!("Password for {email} (an app password for Gmail, Outlook or iCloud), then Enter: ");
                        std::io::stdin().read_line(&mut s)?;
                    } else {
                        std::io::stdin().read_to_string(&mut s)?;
                    }
                    s.trim_end_matches(['\r', '\n']).to_string()
                }
            };
            let a = Account {
                id: 0,
                name,
                username: username.unwrap_or_else(|| email.clone()),
                email,
                imap_host,
                imap_port,
                imap_security,
                smtp_host,
                smtp_port,
                smtp_security,
            };
            imap_sync::connect(&a, &password).context("checking the IMAP login")?.logout().ok();
            if std::env::var("SIEVE_PASSWORD").is_err() {
                imap_sync::store_password(&a.email, &password)?;
            }
            std::fs::create_dir_all(&dir)?;
            let id = Store::open(&dir.join("sieve.db"))?.add_account(&a)?;
            println!("account {id} added: {}", a.email);
        }
        Cmd::Accounts => {
            for a in Store::open(&dir.join("sieve.db"))?.accounts()? {
                println!("{}\t{}\t{}:{} ({})", a.id, a.email, a.imap_host, a.imap_port, a.imap_security);
            }
        }
        Cmd::Once => {
            let db = dir.join("sieve.db");
            let state = daemon::State::new(Store::open(&db)?, Some(db), model(&cli.url, &cfg), cfg);
            daemon::round(&state)?;
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &json!({"status": *state.status.lock().unwrap(), "counts": state.store.lock().unwrap().counts()?})
                )?
            );
        }
        Cmd::Inbox { category, limit, json } => {
            let category = match category.as_deref() {
                None => None,
                Some(c) => Some(
                    Category::parse(c)
                        .with_context(|| format!("unknown category {c}: use reply_today, informative, newsletter or invoice"))?,
                ),
            };
            let st = open_store(&dir)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&api::inbox_view(&st, category, limit)?)?);
            } else {
                for (m, t, _) in st.inbox(category, limit)? {
                    let c = t.map(|t| t.category.as_str()).unwrap_or("-");
                    let when = chrono::DateTime::from_timestamp(m.date, 0).map(|d| d.format("%m-%d %H:%M").to_string()).unwrap_or_default();
                    println!("{:>6}  {when}  {c:<12} {:<28} {}", m.id, m.from_addr.chars().take(28).collect::<String>(), m.subject);
                }
            }
        }
        Cmd::Show { id } => println!("{}", serde_json::to_string_pretty(&api::message_view(&open_store(&dir)?, id)?)?),
        Cmd::Search { query, limit } => {
            let rows = open_store(&dir)?.search(&query, limit)?;
            println!("{}", serde_json::to_string_pretty(&rows.iter().map(api::brief).collect::<Vec<_>>())?);
        }
        Cmd::Followups { status } => {
            println!("{}", serde_json::to_string_pretty(&api::followups_view(&open_store(&dir)?, status.as_deref())?)?)
        }
        Cmd::Status => println!("{}", serde_json::to_string_pretty(&open_store(&dir)?.counts()?)?),
        Cmd::Sync => {
            let st = open_store(&dir)?;
            let mut accounts = vec![];
            for a in st.accounts()? {
                let r = imap_sync::password(&a).and_then(|pw| imap_sync::sync(&st, &a, &pw, cfg.initial_messages));
                accounts.push(match r {
                    Ok(r) => json!({"account": a.email, "new_messages": r.new_messages}),
                    Err(e) => json!({"account": a.email, "error": format!("{e:#}")}),
                });
            }
            let closed = followup::close_answered(&st)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"accounts": accounts, "followups_closed": closed, "counts": st.counts()?}))?
            );
        }
        Cmd::Untriaged { limit } => {
            let st = open_store(&dir)?;
            let accounts = st.accounts()?;
            let p = TriagePrompt::default();
            let rows: Vec<_> = st
                .untriaged(limit)?
                .iter()
                .map(|m| {
                    let reader = accounts.iter().find(|a| a.id == m.account_id).map(|a| a.email.as_str()).unwrap_or("");
                    json!({"id": m.id, "from": m.from_addr, "subject": m.subject, "date": m.date, "text": triage::render(m, reader, &p)})
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "instructions": triage::DEFAULT_SYSTEM,
                    "categories": ["reply_today", "informative", "newsletter", "invoice"],
                    "messages": rows,
                }))?
            );
        }
        Cmd::Triage { file } => {
            let st = open_store(&dir)?;
            let items: Vec<AgentTriage> =
                serde_json::from_str(&std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?)
                    .context("the file must be a JSON array of {\"id\", \"category\", \"reason\"}")?;
            // Check every item before storing any, so a bad file changes nothing.
            let mut out = vec![];
            for it in &items {
                let c = Category::parse(&it.category).with_context(|| {
                    format!("message {}: unknown category {}: use reply_today, informative, newsletter or invoice", it.id, it.category)
                })?;
                match st.message(it.id)? {
                    Some(m) if !m.outgoing => {}
                    Some(_) => bail!("message {} is one you sent: only incoming mail is triaged", it.id),
                    None => bail!("no message {}", it.id),
                }
                out.push(Triage {
                    message_id: it.id,
                    category: c,
                    reason: it.reason.clone(),
                    model: "agent".into(),
                    prompt: "agent".into(),
                    ms: 0,
                });
            }
            for t in &out {
                st.set_triage(t)?;
            }
            println!("{}", serde_json::to_string_pretty(&json!({"stored": out.len(), "counts": st.counts()?}))?);
        }
        Cmd::Outgoing { limit } => {
            let st = open_store(&dir)?;
            let mut rows = vec![];
            for m in st.unchecked_outgoing(limit)? {
                // Older than a month: too late to remind about (as the daemon does).
                if m.date < sieve_core::store::now() - 30 * 86400 {
                    st.mark_checked(m.id)?;
                    continue;
                }
                rows.push(json!({"id": m.id, "to": m.to, "subject": m.subject, "date": m.date,
                    "answered": st.answered_after(&m.thread_id, m.date)?,
                    "might_ask": followup::might_ask(&m.body) || followup::might_ask(&m.subject), "text": followup::render(&m)}));
            }
            println!("{}", serde_json::to_string_pretty(&json!({"instructions": followup::SYSTEM, "messages": rows}))?);
        }
        Cmd::Followup { file } => {
            let st = open_store(&dir)?;
            let items: Vec<AgentFollowup> =
                serde_json::from_str(&std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?)
                    .context("the file must be a JSON array of {\"id\", \"expects_reply\", \"waiting_on\", \"what\"}")?;
            let mut msgs = vec![];
            for it in &items {
                match st.message(it.id)? {
                    Some(m) if m.outgoing => msgs.push(m),
                    Some(_) => bail!("message {} is not one you sent", it.id),
                    None => bail!("no message {}", it.id),
                }
            }
            let mut opened = 0;
            for (it, m) in items.iter().zip(msgs) {
                if it.expects_reply && !st.answered_after(&m.thread_id, m.date)? {
                    st.add_followup(&FollowUp {
                        id: 0,
                        message_id: m.id,
                        thread_id: m.thread_id.clone(),
                        subject: m.subject.clone(),
                        waiting_on: if it.waiting_on.is_empty() {
                            m.to.first().cloned().unwrap_or_default()
                        } else {
                            it.waiting_on.clone()
                        },
                        what: it.what.clone(),
                        sent: m.date,
                        due: followup::working_days_after(m.date, cfg.followup_days),
                        status: "waiting".into(),
                    })?;
                    opened += 1;
                } else {
                    st.mark_checked(m.id)?;
                }
            }
            println!("{}", serde_json::to_string_pretty(&json!({"checked": items.len(), "followups_opened": opened}))?);
        }
        Cmd::Classify { input, output, system, no_reason_first, no_hints, body_chars, name } => {
            let m = model(&cli.url, &cfg);
            let p = TriagePrompt {
                system: match system {
                    Some(f) => std::fs::read_to_string(&f).with_context(|| format!("reading {}", f.display()))?,
                    None => triage::DEFAULT_SYSTEM.to_string(),
                },
                reason_first: !no_reason_first,
                hints: !no_hints,
                body_chars,
                name: name.clone(),
            };
            let recs = jsonl::read(&input)?;
            let mut out = vec![];
            let t0 = Instant::now();
            for (i, r) in recs.iter().enumerate() {
                let msg = r.to_message(i as i64 + 1);
                let reader = if r.owner.is_empty() { r.to.first().cloned().unwrap_or_default() } else { r.owner.clone() };
                let t = triage::classify(m.as_ref(), &msg, &reader, &p)?;
                out.push(Prediction {
                    id: r.id.clone(),
                    label: r.label.clone(),
                    predicted: t.category,
                    reason: t.reason,
                    ms: t.ms,
                    model: t.model,
                    variant: name.clone(),
                });
                if (i + 1) % 25 == 0 {
                    eprintln!("{}/{} ({:.1} s per message)", i + 1, recs.len(), t0.elapsed().as_secs_f64() / (i + 1) as f64);
                }
            }
            jsonl::write(&output, &out)?;
        }
        Cmd::DraftEval { input, sent, output, owner, no_style, examples } => {
            let m = model(&cli.url, &cfg);
            let st = Store::memory()?;
            st.add_account(&Account {
                id: 1,
                name: owner.clone(),
                email: owner.clone(),
                imap_host: "-".into(),
                imap_port: 0,
                imap_security: "-".into(),
                smtp_host: "-".into(),
                smtp_port: 0,
                smtp_security: "-".into(),
                username: "-".into(),
            })?;
            // The owner's sent mail: style and examples. Each case's real reply is left out of both.
            let sent_recs = jsonl::read(&sent)?;
            for (i, r) in sent_recs.iter().enumerate() {
                let mut msg = r.to_message(i as i64 + 1);
                msg.outgoing = true;
                msg.folder = "Sent".into();
                st.insert_message(&msg)?;
            }
            let cases: Vec<DraftCase> = std::fs::read_to_string(&input)?
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(serde_json::from_str)
                .collect::<Result<_, _>>()?;
            let opts = DraftOptions { describe_style: !no_style, examples };
            let mut out = vec![];
            for c in &cases {
                let incoming = c.incoming.to_message(1_000_000);
                let others: Vec<_> = st
                    .sent(1, 10_000)?
                    .into_iter()
                    .filter(|s| s.message_id != format!("{}@bench", c.reply.id) && s.message_id != c.reply.message_id)
                    .collect();
                let learned = style::learn(&others, &owner);
                let exclude: Vec<i64> = st.sent(1, 10_000)?.iter().filter(|s| !others.iter().any(|o| o.id == s.id)).map(|s| s.id).collect();
                let ctx = drafts::Context { before: vec![], examples: drafts::examples(&st, 1, &incoming, opts.examples, &exclude)? };
                let t0 = Instant::now();
                let p =
                    drafts::compose(m.as_ref(), &owner, if opts.describe_style { Some(&learned) } else { None }, &incoming, &ctx, &opts)?;
                out.push(json!({"id": c.incoming.id, "draft": p.body, "reply": c.reply.body, "lang": incoming.lang, "ms": t0.elapsed().as_millis() as u64,
                    "examples": ctx.examples.len(), "style": !no_style}));
                eprint!(".");
            }
            eprintln!();
            jsonl::write(&output, &out)?;
        }
        Cmd::FollowupEval { input, output, no_screen } => {
            let m = model(&cli.url, &cfg);
            let mut out = vec![];
            for (i, r) in jsonl::read(&input)?.iter().enumerate() {
                let msg = r.to_message(i as i64 + 1);
                let screened = followup::might_ask(&msg.body) || followup::might_ask(&msg.subject);
                let t0 = Instant::now();
                let e = if no_screen || screened {
                    let v = sieve_core::llm::parse_json(&m.chat_followup(&msg)?)?;
                    followup::Expectation {
                        expects_reply: v["expects_reply"].as_bool().unwrap_or(false),
                        waiting_on: v["waiting_on"].as_str().unwrap_or("").into(),
                        what: v["what"].as_str().unwrap_or("").into(),
                    }
                } else {
                    followup::Expectation { expects_reply: false, waiting_on: String::new(), what: String::new() }
                };
                out.push(
                    json!({"id": r.id, "label": r.label, "expects_reply": e.expects_reply, "waiting_on": e.waiting_on, "what": e.what,
                    "screened": screened, "ms": t0.elapsed().as_millis() as u64}),
                );
            }
            jsonl::write(&output, &out)?;
        }
        Cmd::SummarizeEval { input, output } => {
            let m = model(&cli.url, &cfg);
            let recs = jsonl::read(&input)?;
            let mut threads: Vec<(String, Vec<sieve_core::Message>)> = vec![];
            for (i, r) in recs.iter().enumerate() {
                let msg = r.to_message(i as i64 + 1);
                match threads.iter_mut().find(|(t, _)| *t == msg.thread_id) {
                    Some((_, v)) => v.push(msg),
                    None => threads.push((msg.thread_id.clone(), vec![msg])),
                }
            }
            let mut out = vec![];
            for (t, mut msgs) in threads {
                msgs.sort_by_key(|m| m.date);
                let t0 = Instant::now();
                let s = summary::summarize(m.as_ref(), &msgs)?;
                out.push(json!({"thread": t, "messages": msgs.len(), "summary": s, "source": summary::render(&msgs), "ms": t0.elapsed().as_millis() as u64}));
                eprint!(".");
            }
            eprintln!();
            jsonl::write(&output, &out)?;
        }
        Cmd::ExportLabels { output } => {
            let st = Store::open(&dir.join("sieve.db"))?;
            let rows: Vec<Record> = st.labelled()?.iter().map(|(m, c)| Record::from_message(m, Some(c.as_str()))).collect();
            if rows.is_empty() {
                bail!("no labelled messages yet: label some in the app (Label mode)");
            }
            jsonl::write(&output, &rows)?;
            println!("{} labelled messages written to {}", rows.len(), output.display());
        }
    }
    Ok(())
}

/// The follow-up question without the regex screen (for --no-screen).
trait FollowupChat {
    fn chat_followup(&self, m: &sieve_core::Message) -> Result<String>;
}

impl FollowupChat for LlamaServer {
    fn chat_followup(&self, m: &sieve_core::Message) -> Result<String> {
        self.chat(followup::SYSTEM, &followup::render(m), Some(&followup::schema()), 120)
    }
}
