//! Speaking to the agent in a machine, over virtax's own channel into it.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use hotfix_agent::proto::{LookRequest, Order, Report};
use prost::Message;
use tokio::time::Instant;
use tokio_stream::StreamExt;
use virtax::MachineHandle;

/// So many seconds, and in a test a tenth of that: there, whoever does not answer never will.
const fn seconds(count: u64) -> Duration {
    Duration::from_millis(count * if cfg!(test) { 100 } else { 1000 })
}

/// How long a machine that has just been given the agent may take to have it running.
pub const STARTS_WITHIN: Duration = seconds(20);
/// How long one that had it running may take to answer again: its processors may be busy.
pub const STILL_THERE_WITHIN: Duration = seconds(3);
/// The longest that the agent takes over anything it is asked, unless its kernel is no longer well.
const ANSWERS_WITHIN: Duration = seconds(10);
/// How long a machine that went down may take until its agent answers again.
pub const COMES_BACK_WITHIN: Duration = seconds(15);
const KNOCK: Duration = Duration::from_millis(20);

async fn call(machine: &MachineHandle, service: &str, method: &str, request: &impl Message) -> Result<Vec<u8>, virtax::Error> {
    let said = tokio_stream::once(request.encode_to_vec());
    let mut answers = machine.call(service, format!("/hotfix.agent.Agent/{method}"), said).await?;
    let mut bytes = Vec::new();
    while let Some(piece) = answers.next().await {
        bytes.extend(piece?);
    }
    Ok(bytes)
}

fn read(answer: &[u8]) -> Result<Report> {
    let report = Report::decode(answer).context("what the agent answers is not understood")?;
    ensure!(!report.build_id.is_empty(), "the agent does not say which kernel it is on");
    Ok(report)
}

/// What `answer` comes to, unless it does not come: a kernel that is not well may let a call wait for ever.
async fn in_time<Answer>(answer: impl Future<Output = Result<Answer, virtax::Error>>) -> Result<Result<Answer, virtax::Error>> {
    tokio::time::timeout(ANSWERS_WITHIN, answer)
        .await
        .with_context(|| format!("the agent has not answered for {ANSWERS_WITHIN:?}"))
}

/// How things are in the machine. Its agent may still be starting.
pub async fn look(machine: &MachineHandle, service: &str, patience: Duration) -> Result<Report> {
    let begun = Instant::now();
    loop {
        let answer = match in_time(call(machine, service, "Look", &LookRequest {})).await {
            Err(_) if begun.elapsed() < patience => continue,
            answer => answer?,
        };
        match answer {
            Ok(answer) => return read(&answer),
            Err(error) if begun.elapsed() > patience => return Err(error).context("the agent does not answer"),
            /* Not there yet, or the machine is not: which of the two, the next look at the machine tells. */
            Err(virtax::Error::Unavailable(_) | virtax::Error::Missing(_) | virtax::Error::Transport(_)) => {
                tokio::time::sleep(KNOCK).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Has the machine carry out an order.
pub async fn settle(machine: &MachineHandle, service: &str, order: &Order) -> Result<Report> {
    read(&in_time(call(machine, service, "Settle", order)).await??)
}
