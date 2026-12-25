use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use hotfix_fix::Trust;
use hotfix_fleet::{Fleet, Go, Phase, Rolled, Seen, Standing, Wanted};
use tokio::sync::mpsc;

use crate::{WantedArgs, keys};

impl WantedArgs {
    fn trust(&self) -> Result<Vec<String>> {
        if self.trust.is_empty() { Ok(vec![keys::read()?.public()]) } else { Ok(self.trust.clone()) }
    }

    fn read(&self) -> Result<Wanted> {
        Wanted::read(&self.fixes, &Trust::read(self.trust()?.iter().map(String::as_str))?)
    }

    async fn fleet(&self) -> Result<Fleet> {
        Fleet::from_env(&self.service, self.trust()?).await
    }
}

fn line(seen: &Seen) -> String {
    let machine = &seen.machine;
    let name = if machine.name.is_empty() { "-" } else { &machine.name };
    let how = match &seen.standing {
        Standing::Right if seen.report.is_none() => format!("{}, with them in its memory", machine.phase),
        Standing::Right => {
            let report = seen.report.as_ref();
            let count = report.map_or(0, |report| report.fixes.iter().filter(|fix| fix.in_force).count());
            let last = report.and_then(|report| report.last.as_ref()).filter(|_| seen.told);
            let still = last.map(|last| format!(", stood still for {:.0} us", Duration::from_nanos(last.stopped_ns).as_secs_f64() * 1e6));
            let asleep = if machine.phase == Phase::Running { "" } else { ", and asleep again" };
            format!("{count} in force{}{asleep}", still.unwrap_or_default())
        }
        Standing::Ready => format!("{}, gets them as it wakes", machine.phase),
        Standing::Not(why) => format!("NOT as wanted: {why}"),
        Standing::Hurt(why) => format!("HURT: {why}"),
        Standing::Beyond(why) => format!("left alone: {why}"),
    };
    let not_made = seen.not_made.iter().cloned().collect::<Vec<_>>().join(", ");
    let not_made = if not_made.is_empty() { not_made } else { format!("; nobody made {not_made} for its kernel") };
    format!("{}  {name:<20} {how}{not_made}  ({:.0} ms)", machine.id, seen.took.as_secs_f64() * 1e3)
}

fn printing() -> (mpsc::Sender<Seen>, tokio::task::JoinHandle<()>) {
    let (says, mut said) = mpsc::channel(64);
    let printing = tokio::spawn(async move {
        while let Some(seen) = said.recv().await {
            println!("{}", line(&seen));
        }
    });
    (says, printing)
}

fn sum(rolled: &Rolled) -> ExitCode {
    let mut parts = vec![format!("{} as wanted", rolled.right), format!("{} ready for when they wake", rolled.ready)];
    for (count, what) in [
        (rolled.not, "not yet as wanted"),
        (rolled.hurt, "hurt"),
        (rolled.beyond, "left alone"),
        (rolled.spared, "not touched, because of that"),
    ] {
        if count > 0 {
            parts.push(format!("{count} {what}"));
        }
    }
    println!("{}", parts.join(", "));
    if rolled.not + rolled.hurt + rolled.spared == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

#[tokio::main]
pub async fn roll(args: &WantedArgs, wake: bool, soak: Duration) -> Result<ExitCode> {
    let (fleet, wanted) = (args.fleet().await?, args.read()?);
    let (says, printing) = printing();
    let rolled = fleet.roll(&wanted, if wake { Go::Wake } else { Go::Tell }, soak, &says).await?;
    drop(says);
    printing.await?;
    Ok(sum(&rolled))
}

#[tokio::main]
pub async fn status(args: &WantedArgs) -> Result<ExitCode> {
    let (fleet, wanted) = (args.fleet().await?, args.read()?);
    let (says, printing) = printing();
    let mut rolled = Rolled::default();
    for seen in fleet.see_all(fleet.machines().await?, &wanted, Go::Look, &says).await {
        rolled.count(&seen.standing);
    }
    drop(says);
    printing.await?;
    Ok(sum(&rolled))
}
