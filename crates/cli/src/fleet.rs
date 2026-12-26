use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use hotfix_fix::Trust;
use hotfix_fleet::{Fleet, Go, Manner, Phase, Point, Rehearsed, Rolled, Said, Seen, Standing, Wanted};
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

    /// As [`Self::read`], for what makes no sense with nothing. A build that failed leaves an empty directory too.
    fn read_some(&self) -> Result<Wanted> {
        let wanted = self.read()?;
        ensure!(!wanted.is_empty(), "{} has no fixes in it", self.fixes.display());
        Ok(wanted)
    }

    pub async fn fleet(&self) -> Result<Fleet> {
        Fleet::from_env(&self.service, self.trust()?).await
    }
}

/// Does `work`, and if it fails or is interrupted takes away the copies of machines that it may have running.
pub async fn cleanly<Done>(fleet: &Fleet, work: impl Future<Output = Result<Done>>) -> Result<Done> {
    match fleet.discard_left_behind().await {
        Ok(0) => {}
        Ok(left) => eprintln!("took away {left} things of copies that an earlier run left behind"),
        Err(error) => eprintln!("copies that an earlier run left behind are still there: {error:#}"),
    }
    let mut ended = signal(SignalKind::terminate())?;
    tokio::select! {
        done = work => {
            if done.is_err() {
                fleet.discard_all().await?;
            }
            done
        }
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
        Standing::Right if seen.report.is_none() => format!("{}, and as wanted in its memory", machine.phase),
        Standing::Right => {
            let report = seen.report.as_ref();
            let count = report.map_or(0, |report| report.fixes.iter().filter(|fix| fix.in_force).count());
            let last = report.and_then(|report| report.last.as_ref()).filter(|_| seen.told.is_some());
            let still =
                last.map(|last| format!(", stood still for {:.0} us", Duration::from_nanos(last.stopped_ns).as_secs_f64() * 1e6));
            let asleep = if machine.phase == Phase::Running { "" } else { ", and asleep again" };
            let unkept = report.filter(|report| !report.unkept.is_empty());
            let forgets = unkept.map(|report| format!(", but a restart would lose them: {}", report.unkept));
            format!("{count} in force{}{asleep}{}", still.unwrap_or_default(), forgets.unwrap_or_default())
        }
        Standing::Ready => {
            let how = if machine.phase == Phase::Stopped { "starts" } else { "wakes" };
            format!("{}, and will be as wanted once it {how}", machine.phase)
        }
        standing => standing.to_string(),
    };
    format!("{}  {name:<20} {how}  ({:.0} ms)", machine.id, seen.took.as_secs_f64() * 1e3)
}

fn rehearsal(rehearsed: &Rehearsed) -> String {
    let kernel = rehearsed.kernel.get(..12).unwrap_or("unknown");
    let how = match &rehearsed.standing {
        _ if rehearsed.fixes == 0 => "there is nothing for it to try".to_owned(),
        standing if standing.is_well() => "went well".to_owned(),
        standing => format!("did NOT go well: {standing}"),
    };
    let took = rehearsed.took.as_secs_f64() * 1e3;
    format!("rehearsal of {} on a copy of {}, kernel {kernel}: {how}  ({took:.0} ms)", rehearsed.fixes, rehearsed.of)
}

fn printing() -> (mpsc::Sender<Said>, tokio::task::JoinHandle<()>) {
    let (says, mut said) = mpsc::channel(64);
    let printing = tokio::spawn(async move {
        while let Some(said) = said.recv().await {
            match &said {
                Said::Rehearsed(rehearsed) => println!("{}", rehearsal(rehearsed)),
                Said::Seen(seen) => println!("{}", line(seen)),
                /* What becomes of the first is still to come, and the others are counted at the end. */
                Said::Found(_) | Said::Spared(_) => {}
            }
        }
    });
    (says, printing)
}

fn sum(rolled: &Rolled) -> ExitCode {
    let mut parts = vec![format!("{} as wanted", rolled.right), format!("{} ready for when they wake", rolled.ready)];
    for (count, what) in [
        (rolled.open, "still open, for nobody forged all fixes for their kernel"),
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
    let rolled = cleanly(&fleet, async { Ok(fleet.roll(fleet.machines().await?, &wanted, how, &says).await) }).await?;
    drop(says);
    printing.await?;
    Ok(sum(&rolled))
}

#[tokio::main]
pub async fn rehearse(args: &WantedArgs, on: &str, soak: Duration) -> Result<ExitCode> {
    let (fleet, wanted) = (args.fleet().await?, args.read_some()?);
    let work = async { fleet.rehearse(&fleet.client.machine(on).get().await?, &wanted, soak).await };
    let rehearsed = cleanly(&fleet, work).await?;
    println!("{}", rehearsal(&rehearsed));
    Ok(if rehearsed.went_well() && rehearsed.fixes > 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

#[tokio::main]
pub async fn bake(args: &WantedArgs, points: &[String], soak: Duration) -> Result<ExitCode> {
    let (fleet, wanted) = (args.fleet().await?, args.read_some()?);
    cleanly(&fleet, async {
        let is = |point: &Point, asked: &String| *asked == point.id.as_str() || *asked == point.name;
        if !points.is_empty() {
            let there = fleet.client.points().list().await?;
            for asked in points {
                ensure!(there.iter().any(|point| is(point, asked)), "there is no point {asked:?}");
            }
        }
        let mut stale = fleet.stale_points(&wanted).await?;
        stale.retain(|point| points.is_empty() || points.iter().any(|asked| is(point, asked)));
        if stale.is_empty() {
            println!("every one of them has the fixes in its memory, or was made anew with them");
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
    for seen in fleet.see_all(fleet.machines().await?, &wanted, &Manner::only(Go::Look), Some(&says)).await {
        rolled.count(&seen.standing);
    }
    drop(says);
    printing.await?;
    Ok(sum(&rolled))
}
