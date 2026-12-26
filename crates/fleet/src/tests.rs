//! What the fleet promises, on a cluster that is not there: with kernels of several kinds, and harm at the worst moments.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use hotfix_fix::{Fix, Function, Kernel, Key, Manifest, Module, Trust, part_of};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::fake::{Does, Fake, Told};
use crate::keep::{Board, Keep};
use crate::machine::{FIXES, KERNEL};
use crate::{Fleet, Go, Halt, Manner, Phase, Rolled, Said, Seen, Standing, Tried, Wanted};

const SOAK: Duration = Duration::from_millis(150);

fn manner(go: Go) -> Manner {
    Manner { halt: Halt::default(), go, soak: SOAK, tried: Some(Tried::default()), leave: None }
}

fn one() -> Wanted {
    Wanted::of_ids(&[("hf_a", "aa")])
}

fn two() -> Wanted {
    Wanted::of_ids(&[("hf_a", "aa"), ("hf_b", "bb")])
}

/// A rollout as `hotfix roll` does one: what came of it, how each machine stood at last, and how many rehearsals went well.
async fn roll_as(fleet: &Fleet, wanted: &Wanted, how: &Manner) -> Result<(Rolled, BTreeMap<String, Seen>, usize)> {
    let (says, mut said) = mpsc::channel(4096);
    let rolled = fleet.roll(fleet.machines().await?, wanted, how, &says).await?;
    drop(says);
    let (mut last, mut well) = (BTreeMap::new(), 0);
    while let Some(said) = said.recv().await {
        match said {
            Said::Rehearsed(rehearsed) => well += usize::from(rehearsed.went_well()),
            Said::Found(seen) | Said::Seen(seen) | Said::Spared(seen) => drop(last.insert(seen.machine.name.clone(), *seen)),
        }
    }
    Ok((rolled, last, well))
}

async fn roll(fleet: &Fleet, wanted: &Wanted) -> Result<(Rolled, BTreeMap<String, Seen>, usize)> {
    roll_as(fleet, wanted, &manner(Go::Tell)).await
}

fn many(fake: &Fake, name: &str, kernel: &str, count: usize) -> Vec<String> {
    (0..count).map(|at| fake.machine(&format!("{name}-{at:02}"), kernel)).collect()
}

/// That these machines, in the order that they were told in, went in waves: 1, and then never more than three times as many
/// as had it and had been watched before.
fn went_in_waves(told: &[Told]) {
    for (at, one) in told.iter().enumerate() {
        let watched = told.iter().filter(|other| other.at + SOAK <= one.at).count();
        assert!(at < 4 * watched + 1, "{} was number {at}, after {watched}", one.name);
    }
}

fn of(told: &[Told], name: &str) -> Vec<Told> {
    told.iter().filter(|told| told.name.starts_with(name)).cloned().collect()
}

#[tokio::test]
async fn each_kernel_has_waves_and_a_rehearsal_of_its_own() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    let (a, b) = (many(&fake, "a", "aa", 9), many(&fake, "b", "bb", 7));
    let (rolled, _, well) = roll(&fleet, &two()).await?;
    assert_eq!((rolled, well), (Rolled { right: 16, ..Rolled::default() }, 2));
    let told = fake.told();
    assert_eq!(told.len(), 16, "and nobody twice");
    went_in_waves(&of(&told, "a"));
    went_in_waves(&of(&told, "b"));
    assert!(a.iter().all(|id| fake.has(id) == ["hf_a"]) && b.iter().all(|id| fake.has(id) == ["hf_b"]));
    assert_eq!(fake.count(), [16, 16, 0, 0], "nothing is left of the copies");

    let (rolled, _, well) = roll(&fleet, &Wanted::default()).await?;
    assert_eq!((rolled.right, well), (16, 0), "to take it away again was part of the rehearsal");
    assert!(a.iter().chain(&b).all(|id| fake.has(id).is_empty()));
    Ok(())
}

#[tokio::test]
async fn harm_that_takes_longer_than_a_wave_still_ends_the_rollout() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    many(&fake, "a", "aa", 9);
    fake.fix("hf_a", "a-00", Does::WarnAfter(SOAK * 3 / 2));
    let (rolled, last, _) = roll(&fleet, &one()).await?;
    assert_eq!(fake.told().first().map(|told| told.name.clone()).as_deref(), Some("a-00"));
    assert_eq!(rolled, Rolled { right: 4, hurt: 1, spared: 4, ..Rolled::default() });
    assert!(matches!(&last["a-00"].standing, Standing::Hurt(why) if why.contains("warned")));

    let before = fake.told().len();
    let (rolled, ..) = roll(&fleet, &one()).await?;
    assert_eq!((rolled.hurt, rolled.spared, fake.told().len()), (1, 4, before), "and nobody gets it as long as one is hurt");
    let (rolled, ..) = roll(&fleet, &Wanted::default()).await?;
    assert_eq!(rolled, Rolled { right: 9, ..Rolled::default() });
    Ok(())
}

#[tokio::test]
async fn one_that_goes_down_is_the_last_that_is_told() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    many(&fake, "a", "aa", 6);
    many(&fake, "b", "bb", 3);
    fake.fix("hf_a", "a-01", Does::Crash);
    let (rolled, last, _) = roll(&fleet, &two()).await?;
    assert_eq!(rolled.hurt, 1);
    assert!(matches!(last["a-01"].standing, Standing::Hurt(_)));
    assert!(of(&fake.told(), "a").len() <= 5, "the second wave is the last");
    Ok(())
}

#[tokio::test]
async fn a_bad_rehearsal_leaves_every_machine_as_it_is() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    many(&fake, "a", "aa", 2);
    many(&fake, "b", "bb", 2);
    fake.fix("hf_b", "hotfix copy", Does::Crash);
    let (rolled, _, well) = roll(&fleet, &two()).await?;
    assert_eq!((rolled, well), (Rolled { spared: 4, ..Rolled::default() }, 1));
    assert!(fake.told().is_empty());
    assert_eq!(fake.count(), [4, 4, 0, 0]);
    Ok(())
}

#[tokio::test]
async fn waves_do_not_grow_while_nobody_can_be_changed() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    many(&fake, "a", "aa", 9);
    ["a-00", "a-01"].iter().for_each(|name| fake.fix("hf_a", name, Does::Nothing));
    let (rolled, ..) = roll(&fleet, &one()).await?;
    assert_eq!(rolled, Rolled { right: 7, not: 2, ..Rolled::default() });
    let told = fake.told();
    let alone = told.windows(2).take(2).all(|two| two[1].at.duration_since(two[0].at) >= SOAK);
    assert!(alone, "the first three went one by one");

    let (fake, fleet) = Fake::start().await;
    many(&fake, "a", "aa", 9);
    many(&fake, "b", "bb", 3);
    (0..9).for_each(|at| fake.fix("hf_a", &format!("a-{at:02}"), Does::Nothing));
    let (rolled, last, _) = roll(&fleet, &two()).await?;
    assert_eq!(rolled, Rolled { right: 3, not: 9, ..Rolled::default() });
    assert_eq!(of(&fake.told(), "a").len(), 3, "the others were left alone");
    assert!(matches!(&last["a-08"].standing, Standing::Not(why) if why.contains("could not be changed")));

    /* The first ones have it now, or it has gone from where they were, and the others are not to wait for them. */
    fake.forget();
    (3..9).for_each(|at| fake.fix("hf_a", &format!("a-{at:02}"), Does::WarnAfter(Duration::MAX)));
    let (rolled, ..) = roll(&fleet, &two()).await?;
    assert_eq!(rolled, Rolled { right: 9, not: 3, ..Rolled::default() });
    Ok(())
}

#[tokio::test]
async fn a_kernel_that_cannot_be_copied_keeps_only_its_own_machines_waiting() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    many(&fake, "a", "aa", 3);
    let b = many(&fake, "b", "bb", 3);
    fake.goes(&b[2], Phase::Hibernated);
    fake.is_not_copied("bb");
    let (rolled, last, _) = roll(&fleet, &two()).await?;
    assert_eq!(rolled, Rolled { right: 3, not: 3, ..Rolled::default() });
    for name in ["b-00", "b-01"] {
        assert!(matches!(&last[name].standing, Standing::Not(why) if why.contains("rehearsed on")), "{:?}", last[name].standing);
    }
    assert!(of(&fake.told(), "b").is_empty());
    Ok(())
}

#[tokio::test]
async fn sleepers_find_their_orders() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    let a = many(&fake, "a", "aa", 4);
    roll(&fleet, &Wanted::of_ids(&[("hf_0", "aa")])).await?;
    fake.goes(&a[2], Phase::Hibernated);
    fake.goes(&a[3], Phase::Stopped);
    let (rolled, ..) = roll(&fleet, &one()).await?;
    assert_eq!(rolled, Rolled { right: 2, ready: 2, ..Rolled::default() });
    fake.forget();
    for id in &a[2..] {
        fake.goes(id, Phase::Running);
        assert_eq!(fake.has(id), ["hf_a"], "as soon as it is awake");
    }
    let (rolled, ..) = roll(&fleet, &one()).await?;
    assert_eq!(rolled.right, 4);
    fake.goes(&a[2], Phase::Hibernated);
    let told = fake.told();
    let (rolled, ..) = roll(&fleet, &one()).await?;
    assert_eq!((rolled.right, fake.told()), (4, told), "it has it in its memory, and is told no more");
    Ok(())
}

#[tokio::test]
async fn a_machine_that_is_stopped_may_start_with_any_kernel() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    let a = many(&fake, "a", "aa", 2);
    many(&fake, "b", "bb", 2);
    roll(&fleet, &two()).await?;
    fake.goes(&a[1], Phase::Stopped);
    fake.is_not_copied("bb");
    let (rolled, ..) = roll(&fleet, &two()).await?;
    assert_eq!(rolled.ready, 1);
    let calls = fake.calls("Inside/Environment");
    let (rolled, ..) = roll(&fleet, &two()).await?;
    assert_eq!((rolled.ready, fake.calls("Inside/Environment")), (1, calls), "the order that it has will do");

    /* There is another kernel by now, and a fix for it. */
    let three = Wanted::of_ids(&[("hf_a", "aa"), ("hf_b", "bb"), ("hf_c", "cc")]);
    fake.machine("c", "cc");
    let (rolled, ..) = roll(&fleet, &three).await?;
    assert_eq!((rolled.right, rolled.ready), (4, 1));
    fake.starts_with("cc");
    fake.goes(&a[1], Phase::Running);
    assert_eq!(fake.has(&a[1]), ["hf_c"]);
    Ok(())
}

#[tokio::test]
async fn one_that_wakes_meanwhile_is_changed_like_those_that_run() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    let a = many(&fake, "a", "aa", 3);
    roll(&fleet, &Wanted::of_ids(&[("hf_0", "aa")])).await?;
    a[1..].iter().for_each(|id| fake.goes(id, Phase::Hibernated));
    /* One wakes while the first is changed, and the other in the very moment in which it is to find its order. */
    let (one_of_them, other) = (a[1].clone(), a[2].clone());
    fake.before("Inside/Environment", &other.clone(), move |fake| fake.goes(&other, Phase::Running));
    fake.before("Agent/Look", &a[0], move |fake| fake.goes(&one_of_them, Phase::Running));
    let (rolled, last, _) = roll(&fleet, &one()).await?;
    assert_eq!(rolled, Rolled { right: 3, ..Rolled::default() }, "{last:?}");
    assert!(a.iter().all(|id| fake.has(id) == ["hf_a"]));
    Ok(())
}

#[tokio::test]
async fn one_kernel_that_is_far_along_opens_nothing_for_another() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    many(&fake, "a", "aa", 9);
    fake.machine("b", "bb");
    many(&fake, "b-asleep", "bb", 8).iter().for_each(|id| fake.goes(id, Phase::Hibernated));
    let (rolled, ..) = roll_as(&fleet, &two(), &manner(Go::Wake)).await?;
    assert_eq!(rolled, Rolled { right: 18, ..Rolled::default() });
    went_in_waves(&of(&fake.told(), "b"));
    Ok(())
}

#[tokio::test]
async fn those_that_do_not_answer_hold_nobody_up() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    let a = many(&fake, "a", "aa", 30);
    roll(&fleet, &Wanted::of_ids(&[("hf_0", "aa")])).await?;
    a[..28].iter().for_each(|id| fake.answers(id, false));
    let begun = std::time::Instant::now();
    let (rolled, ..) = roll(&fleet, &one()).await?;
    assert_eq!(rolled, Rolled { right: 2, not: 28, ..Rolled::default() });
    assert!(begun.elapsed() < Duration::from_secs(4), "{:?}", begun.elapsed());

    /* Now they do, from the second time on that they are asked. */
    fake.forget();
    for id in &a[..28] {
        let its = id.clone();
        fake.before("Machine/Get", id, move |fake| fake.answers(&its, true));
    }
    let (rolled, ..) = roll(&fleet, &one()).await?;
    assert_eq!(rolled, Rolled { right: 30, ..Rolled::default() });
    went_in_waves(&fake.told());
    Ok(())
}

#[tokio::test]
async fn a_command_that_is_done_is_no_harm_and_one_that_fails_is() -> Result<()> {
    for (code, hurt) in [(0, 0), (1, 1)] {
        let (fake, fleet) = Fake::start().await;
        many(&fake, "a", "aa", 3);
        fake.fix("hf_a", "a-01", Does::End(code));
        let (rolled, last, _) = roll(&fleet, &one()).await?;
        assert_eq!(rolled.hurt, hurt, "{code}: {:?}", last["a-01"].standing);
    }
    Ok(())
}

#[tokio::test]
async fn one_that_is_being_stopped_need_not_answer() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    let a = many(&fake, "a", "aa", 5);
    let first = a[0].clone();
    let cluster = fake.clone();
    /* While the second wave is changed, somebody stops the machine of the first. */
    let stopping = tokio::spawn(async move {
        while cluster.told().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cluster.is_to_stop(&first);
        cluster.answers(&first, false);
    });
    let (rolled, last, _) = roll(&fleet, &one()).await?;
    stopping.await?;
    assert_eq!((rolled.hurt, rolled.spared), (0, 0), "{last:?}");
    Ok(())
}

#[tokio::test]
async fn sleepers_that_nobody_knows_are_woken_a_few_at_first() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    let a = many(&fake, "a", "aa", 7);
    a.iter().for_each(|id| fake.goes(id, Phase::Hibernated));
    let (rolled, _, well) = roll_as(&fleet, &one(), &manner(Go::Wake)).await?;
    assert_eq!((rolled, well), (Rolled { right: 7, ..Rolled::default() }, 1));
    went_in_waves(&fake.told());
    for id in &a {
        assert_eq!(fake.has(id), ["hf_a"]);
        assert!(fake.labels(id).contains_key(FIXES) && fake.labels(id)[KERNEL] == "aa");
    }
    let asleep = fleet.machines().await?.iter().filter(|machine| machine.phase == Phase::Hibernated).count();
    assert_eq!(asleep, 7, "and they sleep again");
    Ok(())
}

/* The same, kept to by itself. */

fn write(directory: &Path, id: &str, build_id: &str) -> Result<()> {
    let module = |bytes: &[u8]| Module { part: part_of(bytes), imports: BTreeMap::new() };
    let function = Function { name: "f".into(), file: format!("{id}.c"), address: 0, size: 16, new_size: 16 };
    let manifest = Manifest {
        id: id.into(),
        name: "a fix".into(),
        kernel: Kernel { release: "6".into(), build_id: build_id.into() },
        text: 0,
        text_size: 0,
        needless: None,
        commits: Vec::new(),
        functions: vec![function],
        engine: module(b"e"),
        code: module(b"c"),
        probe: None,
    };
    let file = Fix { manifest, engine: b"e".to_vec(), code: b"c".to_vec(), probe: None }.seal(&key())?;
    std::fs::write(directory.join(format!(".{id}-{build_id}")), file)?;
    Ok(std::fs::rename(directory.join(format!(".{id}-{build_id}")), directory.join(format!("{id}-{build_id}.hotfix")))?)
}

fn key() -> Key {
    Key::from_bytes([1; 32])
}

struct Kept {
    directory: tempfile::TempDir,
    board: watch::Receiver<Board>,
    running: JoinHandle<Result<()>>,
}

impl Drop for Kept {
    fn drop(&mut self) {
        self.running.abort();
    }
}

impl Kept {
    fn begin(fleet: &Fleet, fixes: &[(&str, &str)]) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        fixes.iter().try_for_each(|(id, build_id)| write(directory.path(), id, build_id))?;
        let (board, seen) = watch::channel(Board::default());
        let trust = Trust::read([&*key().public()])?;
        let keep = Keep { fleet: fleet.clone(), directory: directory.path().into(), trust, manner: manner(Go::Tell), board };
        Ok(Self { directory, board: seen, running: tokio::spawn(keep.run()) })
    }

    /// Waits until the board says so.
    async fn until(&mut self, what: &str, is_so: impl Fn(&Board) -> bool) -> Board {
        let so = tokio::time::timeout(Duration::from_secs(20), self.board.wait_for(|board| is_so(board))).await;
        if let Ok(board) = so.map(|board| board.expect("it goes on").clone()) {
            return board;
        }
        panic!("{what}: {:#?}", self.board.borrow().clone())
    }
}

fn stand(board: &Board, standing: &str) -> usize {
    board.machines.values().filter(|row| row.standing == standing).count()
}

#[tokio::test]
async fn newcomers_have_it_at_once_when_their_kernel_has_been_through_it() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    many(&fake, "a", "aa", 6);
    let mut kept = Kept::begin(&fleet, &[("hf_a", "aa"), ("hf_b", "bb")])?;
    kept.until("all have it", |board| stand(board, "right") == 6 && !board.rolling).await;
    went_in_waves(&fake.told());

    fake.forget();
    many(&fake, "new", "aa", 9);
    kept.until("the new ones too", |board| stand(board, "right") == 15).await;
    let told = fake.told();
    let first = told.iter().map(|told| told.at).min().expect("some were");
    assert!(told.len() == 9 && told.iter().all(|told| told.at < first + SOAK), "with no waves any more");
    assert_eq!(kept.board.borrow().rehearsals.len(), 1);

    fake.forget();
    many(&fake, "b", "bb", 6);
    kept.until("those with another kernel", |board| stand(board, "right") == 21).await;
    assert_eq!(kept.board.borrow().rehearsals.len(), 2, "that had to be rehearsed on first");
    went_in_waves(&fake.told());
    Ok(())
}

#[tokio::test]
async fn a_kernel_that_cannot_be_copied_is_not_tried_all_the_time() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    many(&fake, "a", "aa", 2);
    many(&fake, "b", "bb", 2);
    fake.is_not_copied("bb");
    let mut kept = Kept::begin(&fleet, &[("hf_a", "aa"), ("hf_b", "bb")])?;
    kept.until("those that can", |board| stand(board, "right") == 2 && stand(board, "not") == 2 && !board.rolling).await;
    many(&fake, "new", "aa", 2);
    kept.until("newcomers of the other kernel", |board| stand(board, "right") == 4).await;
    /* One with a kernel that waits has all gone through again, but not to be copied once more. */
    let captures = fake.calls("Machine/Capture");
    fake.machine("b-new", "bb");
    kept.until("one more", |board| stand(board, "not") == 3 && board.machines.len() == 7 && !board.rolling).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let lists = fake.calls("Machine/List");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!((fake.calls("Machine/Capture"), fake.calls("Machine/List")), (captures, lists), "it is quiet");
    assert!(of(&fake.told(), "b").is_empty());
    Ok(())
}

#[tokio::test]
async fn one_that_hangs_long_after_is_noticed() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    many(&fake, "a", "aa", 2);
    fake.fix("hf_a", "a-01", Does::HangAfter(SOAK * 4));
    let mut kept = Kept::begin(&fleet, &[("hf_a", "aa")])?;
    kept.until("all have it", |board| stand(board, "right") == 2 && !board.rolling).await;
    let board = kept.until("one hangs", |board| board.halted.is_some()).await;
    assert_eq!((stand(&board, "hurt"), stand(&board, "right")), (1, 1));
    let new = fake.machine("new", "aa");
    kept.until("a new one", |board| board.machines.len() == 3).await;
    tokio::time::sleep(SOAK * 4).await;
    assert!(fake.has(&new).is_empty(), "nobody gets it any more");
    Ok(())
}

#[tokio::test]
async fn one_that_is_started_anew_by_somebody_is_not_hurt() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    let a = many(&fake, "a", "aa", 2);
    let mut kept = Kept::begin(&fleet, &[("hf_a", "aa")])?;
    kept.until("all have it", |board| stand(board, "right") == 2 && !board.rolling).await;
    fake.goes(&a[0], Phase::Stopped);
    kept.until("one is stopped", |board| stand(board, "ready") == 1).await;
    fake.goes(&a[0], Phase::Running);
    kept.until("and runs again", |board| stand(board, "right") == 2).await;
    /* It is looked at as one on trial a few times. */
    tokio::time::sleep(Duration::from_secs(5)).await;
    let board = kept.board.borrow().clone();
    assert_eq!((stand(&board, "right"), board.halted), (2, None));
    Ok(())
}

#[tokio::test]
async fn nobody_is_said_to_be_right_before_that_is_known() -> Result<()> {
    let (fake, fleet) = Fake::start().await;
    many(&fake, "a", "aa", 5);
    let mut kept = Kept::begin(&fleet, &[("hf_a", "aa")])?;
    kept.until("all have it", |board| stand(board, "right") == 5 && !board.rolling).await;
    let mut board = kept.board.clone();
    let watching = tokio::spawn(async move {
        loop {
            let now = board.borrow_and_update().clone();
            let in_force = |row: &crate::keep::Row| row.in_force.contains(&"hf_b".to_owned());
            if now.fixes.len() == 2 {
                let lies = now.machines.values().filter(|row| row.standing == "right" && !in_force(row)).count();
                assert_eq!(lies, 0, "{:#?}", now.machines);
            }
            if now.fixes.len() == 2 && stand(&now, "right") == 5 {
                return;
            }
            board.changed().await.expect("it goes on");
        }
    });
    write(kept.directory.path(), "hf_b", "aa")?;
    tokio::time::timeout(Duration::from_secs(20), watching).await??;
    let had = fleet.machines().await?.iter().map(|machine| fake.has(machine.id.as_str())).collect::<BTreeSet<_>>();
    assert_eq!(had, BTreeSet::from([vec!["hf_a".to_owned(), "hf_b".to_owned()]]));
    Ok(())
}
