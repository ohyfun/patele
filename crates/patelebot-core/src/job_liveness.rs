//! Job-liveness classification for open `agent_spawn` rows.
//!
//! Historical note: upstream shipped a detached background-job pool
//! (per-job `state.json` files) whose liveness the orchestrator,
//! status surface, and project-removal guard all probed. This fork
//! drives a single agent runtime (pi) whose sessions are managed by
//! the daemon — there is no detached job pool and therefore no
//! state files to probe.
//!
//! The `JobLiveness` shape and the probe seam stay because the
//! progress / cost machinery is generic: unit tests drive custom
//! probes through [`crate::progress::current_agent_sessions_with_liveness`]
//! and [`crate::queries::compute_cost_summary`]. The production probe
//! honestly reports "no job state exists" — an open spawn without a
//! matching `agent_done` is a phantom row.

/// Liveness verdict for one open `agent_spawn` row.
#[derive(Debug, Clone, PartialEq)]
pub enum JobLiveness {
    /// The job is still working. Treat the matching `agent_spawn` as
    /// legitimately running.
    Running,
    /// The job is gone or finished. Caller should emit a synthetic
    /// `agent_done` to retire the outstanding `agent_spawn`.
    Terminal {
        /// Coarse terminal status (`"completed"`, `"stopped"`,
        /// `"killed"`, …).
        status: &'static str,
        /// Residual cost to attribute to the session (0.0 when no
        /// job state exists to read).
        cost_usd: f64,
    },
}

/// Production probe. This fork has no detached background jobs, so
/// every open spawn resolves to `Terminal` with zero residual cost:
/// pi sessions report their cost through `agent_done` events written
/// by the progress bridge; a spawn without one is a phantom row.
pub fn probe_job(_job_id: Option<&str>) -> JobLiveness {
    JobLiveness::Terminal {
        status: "killed",
        cost_usd: 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_job_is_always_terminal() {
        for job_id in [None, Some("abc123"), Some("")] {
            assert_eq!(
                probe_job(job_id),
                JobLiveness::Terminal {
                    status: "killed",
                    cost_usd: 0.0,
                }
            );
        }
    }
}
