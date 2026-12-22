//! Claude Code consumes streamed user messages at tool boundaries. Replayed
//! user events acknowledge the supplied UUID. A late message may start another
//! turn in the same process, so a result before its replay is not final.
use std::collections::HashMap;
use std::io;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};

use super::{
    AgentContext, SteerReceipt,
    steering::{Ack, Steering},
};

async fn write_message(stdin: &mut ChildStdin, text: &str) -> io::Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    let mut message =
        json!({"type":"user","uuid":id,"message":{"role":"user","content":text}}).to_string();
    message.push('\n');
    stdin.write_all(message.as_bytes()).await?;
    stdin.flush().await?;
    Ok(id)
}

pub async fn exchange(
    live: &Steering,
    ctx: &AgentContext,
    prompt: &str,
    mut stdin: ChildStdin,
    stdout: ChildStdout,
    original_completed: &mut bool,
) -> io::Result<Value> {
    let mut lines = BufReader::new(stdout).lines();
    write_message(&mut stdin, prompt).await?;
    ctx.start_compression_tracking();
    let mut inbox = live.register(ctx);
    let mut pending: HashMap<String, Ack> = HashMap::new();
    let result = loop {
        tokio::select! {
            biased;
            line = lines.next_line() => {
                let Some(line) = line? else {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Claude exited before returning a result"));
                };
                let Ok(event) = serde_json::from_str::<Value>(&line) else { continue };
                match event["type"].as_str() {
                    Some("user") if event["isReplay"] == true => {
                        if let Some(id) = event["uuid"].as_str()
                            && let Some(ack) = pending.remove(id) {
                            let receipt = if *original_completed {
                                SteerReceipt::next_turn()
                            } else {
                                SteerReceipt::merged()
                            };
                            let _ = ack.send(Some(receipt));
                        }
                    }
                    Some("system") if event["subtype"] == "compact_boundary" => {
                        ctx.record_compression();
                    }
                    Some("assistant") => {
                        if let Some(out) = &ctx.live_output
                            && let Some(blocks) = event["message"]["content"].as_array() {
                            for block in blocks {
                                if let Some(text) = block["text"].as_str() { out.append(text.as_bytes()); }
                            }
                        }
                    }
                    // Only the configured run timeout bounds a turn. A slow
                    // replay can arrive after the caller's delivery notice.
                    Some("result") => {
                        if event["is_error"] == true || pending.is_empty() {
                            break event;
                        }
                        // The next result belongs to a separate turn. Keep
                        // this fact even if the exchange is cancelled by timeout.
                        *original_completed = true;
                    }
                    _ => {}
                }
            }
            Some(follow) = inbox.rx.recv() => {
                if let Some((text, ack)) = follow.begin() {
                    let id = write_message(&mut stdin, &text).await?;
                    pending.insert(id, ack);
                }
            }
        }
    };
    drop(inbox);
    drop(stdin);
    while lines.next_line().await?.is_some() {}
    Ok(result)
}
