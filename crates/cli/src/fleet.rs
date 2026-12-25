use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use hotfix_fix::Trust;
use hotfix_fleet::{Fleet, Go, Manner, Phase, Rehearsed, Rolled, Said, Seen, Standing, Wanted};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::{WantedArgs, keys};

impl WantedArgs {
    pub fn trust(&self) -> Result<Vec<String>> {
        if self.trust.is_empty() { Ok(vec![keys::read()?.public()]) } else { Ok(self.trust.clone()) }
    }

    fn read(&self) -> Result<Wanted> {
        Wanted::read(&self.fixes, &Trust::read(self.trust()?.iter().map(String::as_str))?)
    }

    pub async fn fleet(&self) -> Result<Fleet> {
        Fleet::from_env(&self.service, self.trust()?).await
    }
}

/// Does `work`, and if it is interrupted takes away the copies of machines that it may have running.
pub async fn cleanly<Done>(fleet: &Fleet, work: impl Future<Output = Result<Done>>) -> Result<Done> {
    let left = fleet.discard_left_behind().await?;
    if left > 0 {
        eprintln!("took away {left} things of copies that an earlier run left behind");
    }
    let mut ended = signal(SignalKind::terminate())?;
    tokio::select! {
        done = work => done,
        _ = tokio::signal::ctrl_c() => stopped(fleet).await,
        _ = ended.recv() => stopped(fleet).await,
    }
}

async fn stopped<Done>(fleet: &Fleet) -> Result<Done> {
    eprintln!("interrupted: taking away the copies");
    fleet.discard_all().await?;
    bail!("interrupted. Machines that were changed stay so, and the same command goes on from there")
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
            let still =
                last.map(|last| format!(", stood still for {:.0} us", Duration::from_nanos(last.stopped_ns).as_secs_f64() * 1e6));
            let asleep = if machine.phase == Phase::Running { "" } else { ", and asleep again" };
            format!("{count} in force{}{asleep}", still.unwrap_or_default())
        }
        Standing::Ready => {
            format!("{}, gets them as it {}", machine.phase, if machine.phase == Phase::Stopped { "starts" } else { "wakes" })
        }
        standing => standing.to_string(),
    };
    format!("{}  {name:<20} {how}  ({:.0} ms)", machine.id, seen.took.as_secs_f64() * 1e3)
}

fn rehearsal(rehearsed: &Rehearsed) -> String {
    let kernel = rehearsed.kernel.get(..12).unwrap_or("unknown");
    let how = if rehearsed.went_well() { "went well".to_owned() } else { format!("did NOT go well: {}", rehearsed.standing) };
    format!("rehearsal on a copy of {}, kernel {kernel}: {how}  ({:.0} ms)", rehearsed.of, rehearsed.took.as_secs_f64() * 1e3)
}

fn printing() -> (mpsc::Sender<Said>, tokio::task::JoinHandle<()>) {
    let (says, mut said) = mpsc::channel(64);
    let printing = tokio::spawn(async move {
        while let Some(said) = said.recv().await {
            match &said {
                Said::Rehearsed(rehearsed) => println!("{}", rehearsal(rehearsed)),
                Said::Seen(seen) => println!("{}", line(seen)),
                /* They are counted at the end. */
                Said::Spared(_) => {}
            }
        }
    });
    (says, printing)
}

fn sum(rolled: &Rolled) -> ExitCode {
    let mut parts = vec![format!("{} as wanted", rolled.right), format!("{} ready for when they wake", rolled.ready)];
    for (count, what) in [
        (rolled.open, "still open, for nobody forged a fix for their kernel"),
        (rolled.not, "not yet as wanted"),
        (rolled.hurt, "hurt"),
        (rolled.beyond, "left alone"),
        (rolled.spared, "not touched"),
    ] {
        if count > 0 {
            parts.push(format!("{count} {what}"));
        }
    }
    println!("{}", parts.join(", "));
    if rolled.open + rolled.not + rolled.hurt + rolled.spared == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

#[tokio::main]
pub async fn roll(args: &WantedArgs, undo_all: bool, how: &Manner) -> Result<ExitCode> {
    let wanted = args.read()?;
    /* A build that failed leaves an empty directory too, and no fleet should lose its fixes to that. */
    ensure!(
        !wanted.is_empty() || undo_all,
        "{} has no fixes in it, so this would take every fix away from every machine: say --undo-all if you mean to",
        args.fixes.display()
    );
    let fleet = args.fleet().await?;
    let (says, printing) = printing();
    let rolled = cleanly(&fleet, async { fleet.roll(fleet.machines().await?, &wanted, how, &says).await }).await?;
    drop(says);
    printing.await?;
    Ok(sum(&rolled))
}

#[tokio::main]
pub async fn rehearse(args: &WantedArgs, on: &str, soak: Duration) -> Result<ExitCode> {
    let (fleet, wanted) = (args.fleet().await?, args.read()?);
    let work = async { fleet.rehearse(&fleet.client.machine(on).get().await?, &wanted, soak).await };
    let rehearsed = cleanly(&fleet, work).await?;
    println!("{}", rehearsal(&rehearsed));
    Ok(if rehearsed.went_well() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

#[tokio::main]
pub async fn bake(args: &WantedArgs, points: &[String], soak: Duration) -> Result<ExitCode> {
    let (fleet, wanted) = (args.fleet().await?, args.read()?);
    cleanly(&fleet, async {
        let mut stale = fleet.stale_points(&wanted).await?;
        if !points.is_empty() {
            stale.retain(|point| points.iter().any(|asked| *asked == point.id.as_str() || *asked == point.name));
        }
        let mut all = ExitCode::SUCCESS;
        for point in stale {
            let begun = Instant::now();
            match fleet.bake(&point, &wanted, soak).await {
                Ok(new) => {
                    println!("{}  {:<20} is now {new}  ({:.0} ms)", point.id, point.name, begun.elapsed().as_secs_f64() * 1e3)
                }
                Err(error) => {
                    println!("{}  {:<20} stays as it is: {error:#}", point.id, point.name);
                    all = ExitCode::FAILURE;
                }
            }
        }
        Ok(all)
    })
    .await
}

#[tokio::main]
pub async fn status(args: &WantedArgs) -> Result<ExitCode> {
    let (fleet, wanted) = (args.fleet().await?, args.read()?);
    let (says, printing) = printing();
    let mut rolled = Rolled::default();
    for seen in fleet.see_all(fleet.machines().await?, &wanted, Go::Look, Some(&says)).await {
        rolled.count(&seen.standing);
    }
    drop(says);
    printing.await?;
    Ok(sum(&rolled))
}
