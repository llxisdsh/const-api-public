use super::{Idle, Saved};
use std::{collections::VecDeque, sync::Mutex, time::Duration};
use tokio::{sync::oneshot, task::JoinHandle, time::Instant};

const MIB: u64 = 1 << 20;
// A Windows agy front + tool worker used ~285 MiB private memory on a short
// turn. Leave room for longer histories and the next active request.
const WARM_SLOT_BYTES: u64 = 384 * MIB;
const DISK_SLOT_BYTES: u64 = 64 * MIB;
const MAX_PARKED: usize = 128;
const WARM_TTL: Duration = Duration::from_secs(30 * 60);
const WORKSPACE_TTL: Duration = Duration::from_secs(2 * 60 * 60);
const RESOURCE_CHECK: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
struct Limits {
    warm: usize,
    total: usize,
}

impl Limits {
    const FALLBACK: Self = Self { warm: 4, total: 16 };

    fn from_resources(memory: Option<(u64, u64)>, disk_free: Option<u64>, parked: usize) -> Self {
        let total = disk_free.map_or(Self::FALLBACK.total, |free| {
            (free.saturating_sub(1024 * MIB) / DISK_SLOT_BYTES).min(MAX_PARKED as u64) as usize
        });
        let warm = memory
            .filter(|(ram, _)| *ram > 0)
            .map_or(Self::FALLBACK.warm, |(ram, free)| {
                let reserve = (ram / 8).max(1024 * MIB);
                // Free RAM already excludes the live workers. Use its headroom
                // to grow or shrink their count, still capped at a quarter of RAM.
                let warm_bytes = WARM_SLOT_BYTES * parked as u64;
                let budget = (ram / 4).min(free.saturating_add(warm_bytes).saturating_sub(reserve));
                (budget / WARM_SLOT_BYTES).min(MAX_PARKED as u64) as usize
            });
        Self {
            warm: warm.min(total),
            total,
        }
    }

    fn read(parked: usize) -> Self {
        let memory = sysinfo::System::new().ok().map(|mut system| {
            system.refresh_memory_specifics(sysinfo::MemoryRefreshKind::nothing().with_ram());
            let host = (system.total_memory(), system.available_memory());
            #[cfg(target_os = "linux")]
            {
                // A supplier may run in a nested cgroup below the mount root.
                let pid = sysinfo::Pid::from_u32(std::process::id());
                system.refresh_processes_specifics(
                    sysinfo::ProcessesToUpdate::Some(&[pid]),
                    false,
                    sysinfo::ProcessRefreshKind::nothing().without_tasks(),
                );
                if let Some(group) = system
                    .process(pid)
                    .and_then(sysinfo::Process::cgroup_limits)
                {
                    return (
                        host.0.min(group.total_memory),
                        host.1.min(group.free_memory),
                    );
                }
            }
            host
        });
        Self::from_resources(
            memory,
            fs2::available_space(std::env::temp_dir()).ok(),
            parked,
        )
    }
}

struct Pool {
    // Ordered by completion of the most recent turn. Checked-out or active
    // processes never belong to this collection and cannot be evicted here.
    entries: VecDeque<Idle>,
    limits: Limits,
    monitor: Option<JoinHandle<()>>,
}

static POOL: Mutex<Pool> = Mutex::new(Pool {
    entries: VecDeque::new(),
    limits: Limits::FALLBACK,
    monitor: None,
});

impl Pool {
    fn trim(&mut self, now: Instant) {
        self.entries
            .retain(|e| !e.claim.is_closed() && now - e.since < WORKSPACE_TTL);
        let excess = self.entries.len().saturating_sub(self.limits.total);
        self.entries.drain(..excess);
        let mut kept = 0;
        for entry in self.entries.iter_mut().rev() {
            if entry.cool.as_ref().is_none_or(oneshot::Sender::is_closed) {
                continue;
            }
            if kept < self.limits.warm && now - entry.since < WARM_TTL {
                kept += 1;
            } else if let Some(signal) = entry.cool.take() {
                let _ = signal.send(());
            }
        }
    }
}

pub(super) fn insert(entry: Idle) {
    let mut pool = POOL.lock().expect("agy continuation lock");
    if pool.monitor.as_ref().is_none_or(JoinHandle::is_finished) {
        let sample: fn(usize) -> Limits = Limits::read;
        #[cfg(test)]
        let sample: fn(usize) -> Limits = if super::super::tests::mock_cli().is_some() {
            // Protocol fixtures must exercise both live and disk paths on small CI hosts.
            const FIXTURE: Limits = Limits {
                warm: super::super::tests::MockCli::WARM_SLOTS,
                total: 16,
            };
            pool.limits = FIXTURE;
            |_| FIXTURE
        } else {
            sample
        };
        pool.monitor = Some(tokio::spawn(monitor(sample)));
    }
    pool.entries.push_back(entry);
    pool.trim(Instant::now());
}

// Sample off the request path. A machine that becomes busy sheds idle workers
// even if no further requests arrive. Only one monitor runs for the whole supplier.
async fn monitor(sample: fn(usize) -> Limits) {
    loop {
        let parked = POOL
            .lock()
            .expect("agy continuation lock")
            .entries
            .iter()
            .filter(|e| {
                !e.claim.is_closed() && e.cool.as_ref().is_some_and(|cool| !cool.is_closed())
            })
            .count();
        let limits = tokio::task::spawn_blocking(move || sample(parked))
            .await
            .unwrap_or(Limits::FALLBACK);
        {
            let mut pool = POOL.lock().expect("agy continuation lock");
            if pool
                .monitor
                .as_ref()
                .is_none_or(|job| job.id() != tokio::task::id())
            {
                return;
            }
            pool.limits = limits;
            pool.trim(Instant::now());
            if pool.entries.is_empty() {
                pool.monitor = None;
                return;
            }
        }
        tokio::time::sleep(RESOURCE_CHECK).await;
    }
}

pub(super) fn take_unique(matches: impl Fn(&Idle) -> bool) -> Option<Idle> {
    let mut pool = POOL.lock().expect("agy continuation lock");
    pool.trim(Instant::now());
    let mut found = pool.entries.iter().enumerate().filter(|(_, e)| matches(e));
    let (index, _) = found.next()?;
    // Identical public transcripts can have different private CLI state.
    if found.next().is_some() {
        return None;
    }
    pool.entries.remove(index)
}

pub(crate) async fn clear_idle_workspaces() {
    let entries = {
        let mut pool = POOL.lock().expect("agy continuation lock");
        if let Some(job) = pool.monitor.take() {
            job.abort();
        }
        pool.limits = Limits::FALLBACK;
        std::mem::take(&mut pool.entries)
    };
    futures_util::future::join_all(entries.into_iter().map(|entry| async move {
        let (owner, saved) = oneshot::channel();
        if entry.claim.send(owner).is_ok()
            && let Ok(Saved::Running(live)) = saved.await
        {
            live.session.close_after_turn(false).await;
        }
        drop(entry.cool);
    }))
    .await;
}

#[cfg(test)]
mod tests {
    use super::super::{AssistantReply, Continuation};
    use super::*;

    #[test]
    fn antigravity_agy_sizes_idle_capacity_from_host_headroom() {
        const GIB: u64 = 1024 * MIB;
        for (ram, free, disk, warm, total) in [
            (64, 37, 100, 42, 128),
            (64, 9, 100, 2, 128),
            (64, 8, 100, 0, 128),
            (8, 6, 100, 5, 128),
            (64, 37, 2, 16, 16),
            (64, 37, 1, 0, 0),
            (512, 384, 200, 128, 128),
        ] {
            let limits = Limits::from_resources(Some((ram * GIB, free * GIB)), Some(disk * GIB), 0);
            assert_eq!((limits.warm, limits.total), (warm, total));
        }
        for (available_mib, parked, expected) in [
            (3584, 0, 4),
            (3584, 4, 8),
            (2048, 4, 4),
            (1664, 4, 3),
            (512, 4, 0),
        ] {
            assert_eq!(
                Limits::from_resources(
                    Some((16 * GIB, available_mib * MIB)),
                    Some(100 * GIB),
                    parked
                )
                .warm,
                expected
            );
        }
        let unknown = Limits::from_resources(None, None, 0);
        assert_eq!((unknown.warm, unknown.total), (4, 16));
    }

    #[test]
    fn antigravity_agy_expires_and_sheds_oldest_idle_sessions_first() {
        let now = Instant::now() + WORKSPACE_TTL;
        let mut pool = Pool {
            entries: VecDeque::new(),
            limits: Limits { warm: 2, total: 5 },
            monitor: None,
        };
        let mut receivers = Vec::new();
        for age in [
            WORKSPACE_TTL,
            WARM_TTL,
            WARM_TTL / 2,
            WARM_TTL / 3,
            Duration::ZERO,
        ] {
            let (claim, request) = oneshot::channel();
            let (cool, cooled) = oneshot::channel();
            pool.entries.push_back(Idle {
                since: now - age,
                previous: Continuation {
                    scope: [0; 32],
                    history: [0; 32],
                    turns: 1,
                    anthropic: false,
                },
                reply: AssistantReply::default(),
                claim,
                cool: Some(cool),
            });
            receivers.push((request, cooled));
        }
        pool.trim(now);
        assert_eq!(pool.entries.len(), 4);
        assert!(matches!(
            receivers[0].0.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert!(receivers[1].1.try_recv().is_ok()); // Warm TTL, disk still available.
        assert!(receivers[2].1.try_recv().is_ok()); // Outside the two newest.
        pool.limits = Limits { warm: 1, total: 2 };
        pool.trim(now);
        assert_eq!(pool.entries.len(), 2);
        assert!(receivers[3].1.try_recv().is_ok());
        assert_eq!(
            receivers[4].1.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
        pool.trim(now + WORKSPACE_TTL);
        assert!(pool.entries.is_empty());
    }
}
