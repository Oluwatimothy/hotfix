//! Speaking to the agent in a machine, over virtax's own channel into it.

use std::time::Duration;

use anyhow::{Context, Result};
use hotfix_agent::proto::{LookRequest, Order, Report};
use prost::Message;
use tokio::time::Instant;
use tokio_stream::StreamExt;
use virtax::MachineHandle;

/// How long a machine that has just been given the agent may take to have it running.
const STARTS_WITHIN: Duration = Duration::from_secs(20);
const KNOCK: Duration = Duration::from_millis(20);

async fn call<Answer: Message + Default>(
    machine: &MachineHandle,
    service: &str,
    method: &str,
    request: &impl Message,
) -> Result<Answer, virtax::Error> {
    let said = tokio_stream::once(request.encode_to_vec());
    let mut answers = machine.call(service, format!("/hotfix.agent.Agent/{method}"), said).await?;
    let mut bytes = Vec::new();
    while let Some(piece) = answers.next().await {
        bytes.extend(piece?);
    }
    Ok(Answer::decode(&*bytes).unwrap_or_default())
}

/// How things are in the machine. Its agent may still be starting.
pub async fn look(machine: &MachineHandle, service: &str) -> Result<Report> {
    let begun = Instant::now();
    loop {
        match call::<Report>(machine, service, "Look", &LookRequest {}).await {
            Ok(report) if !report.build_id.is_empty() => return Ok(report),
            Ok(_) => anyhow::bail!("the agent does not say which kernel it is on"),
            Err(error) if begun.elapsed() > STARTS_WITHIN => return Err(error).context("the agent does not answer"),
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
    Ok(call(machine, service, "Settle", order).await?)
}
