use std::{
    collections::HashMap,
    fmt,
    num::NonZeroUsize,
    sync::{Arc, RwLock},
};

use rand::RngExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::{proxy_runtime::connect::stream::StreamConnectorTable, ttl_cell::TtlCell};

use super::{
    DisplayChain, GaugedRouteChain, HopConfig, PROBE_ROUND_INTERVAL, ProbeFutures, ProbeRtt,
    RouteHop, WeightedRouteChain, WeightedRouteChainBuildError, WeightedRouteChainBuilder,
    chain_selection::{EligibilityGate, RttSlot, ScoredChain, chain_score, pick_weighted},
};

/// Scores for the "Calculated scores" log line: each chain rendered by
/// its hop names (or addresses) with its [0,1] score at most two decimals
/// (no trailing `.0`), instead of the bare chain index and full f64 Debug
/// precision.
struct ScoresLog<'a, H: RouteHop = HopConfig>(&'a [(usize, f64)], &'a [GaugedRouteChain<H>]);
impl<H: RouteHop> fmt::Display for ScoresLog<'_, H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[")?;
        for (i, (index, score)) in self.0.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            let chain = &self.1[*index].weighted().chain;
            write!(
                f,
                "({}, {})",
                DisplayChain::new(chain),
                super::fmt_2dec(*score)
            )?;
        }
        write!(f, "]")?;
        Ok(())
    }
}
impl<H: RouteHop> fmt::Debug for ScoresLog<'_, H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// The merged-config registries plus runtime handles the route builders resolve
/// their names against.
#[derive(Clone)]
pub struct Registries<'caller, H: RouteHop = HopConfig> {
    pub conn: &'caller HashMap<Arc<str>, H>,
    pub matcher: &'caller Arc<HashMap<Arc<str>, crate::matcher::Matcher>>,
    pub conn_selector: &'caller HashMap<Arc<str>, RouteSelector<H>>,
    pub tracer: &'caller Arc<dyn ProbeRtt<H> + Send + Sync>,
    pub connector_table: &'caller Arc<StreamConnectorTable>,
    pub cancellation: CancellationToken,
}

impl<H: RouteHop> fmt::Debug for Registries<'_, H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registries")
            .field("conn", &self.conn)
            .field("matcher", &self.matcher)
            .field("conn_selector", &self.conn_selector)
            .field("connector_table", &self.connector_table)
            .field("cancellation", &self.cancellation)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteSelectorBuilder<H: RouteHop = HopConfig> {
    pub chains: Vec<WeightedRouteChainBuilder<H>>,
    #[serde(default, alias = "trace_rtt")]
    pub probe_rtt: bool,
    pub active_chains: Option<NonZeroUsize>,
    #[serde(default)]
    pub max_rtt_ratio: Option<f64>,
}
impl<H: RouteHop> RouteSelectorBuilder<H> {
    pub fn resolve(
        self,
        registries: &Registries<'_, H>,
        probes: &mut ProbeFutures,
    ) -> Result<RouteSelector<H>, RouteSelectorBuildError> {
        let chains = self
            .chains
            .into_iter()
            .map(|c| c.resolve(registries))
            .collect::<Result<_, _>>()
            .map_err(RouteSelectorBuildError::ChainConfig)?;
        let tracer = match self.probe_rtt {
            true => Some(registries.tracer.clone()),
            false => None,
        };
        RouteSelector::new(
            chains,
            tracer,
            self.active_chains,
            self.max_rtt_ratio,
            registries.cancellation.clone(),
            probes,
        )
        .map_err(Into::into)
    }
}
#[derive(Debug, Error)]
pub enum RouteSelectorBuildError {
    #[error("Chain config is invalid: {0}")]
    ChainConfig(#[source] WeightedRouteChainBuildError),
    #[error("{0}")]
    RouteSelector(#[from] RouteSelectorError),
}

#[derive(Debug, Clone)]
pub enum RouteSelector<H: RouteHop = HopConfig> {
    Empty,
    Some(NonEmptyRouteSelector<H>),
}
impl<H: RouteHop> RouteSelector<H> {
    /// Build the selector.
    ///
    /// Probe futures are collected into the caller-owned [`ProbeFutures`]
    /// collector (`probes`) rather than spawned: they are started only at the
    /// commit boundary, when they are spawned into the server-owned `JoinSet`,
    /// which is drained with `result.unwrap()` so probe panics propagate. A
    /// failed or abandoned prepare drops only unspawned futures.
    pub fn new(
        chains: Vec<WeightedRouteChain<H>>,
        tracer: Option<Arc<dyn ProbeRtt<H> + Send + Sync>>,
        active_chains: Option<NonZeroUsize>,
        max_rtt_ratio: Option<f64>,
        cancellation: CancellationToken,
        probes: &mut ProbeFutures,
    ) -> Result<Self, RouteSelectorError> {
        if chains.is_empty() {
            return Ok(Self::Empty);
        }
        let selector = NonEmptyRouteSelector::new(
            chains,
            tracer,
            active_chains,
            max_rtt_ratio,
            cancellation,
            probes,
        )?;
        Ok(Self::Some(selector))
    }
}

#[derive(Debug, Clone)]
pub struct NonEmptyRouteSelector<H: RouteHop = HopConfig> {
    chains: Arc<[GaugedRouteChain<H>]>,
    cum_weight: NonZeroUsize,
    score_store: Arc<RwLock<ScoreStore>>,
    active_chains: NonZeroUsize,
    gate: Option<EligibilityGate>,
    /// The probe kind for selector logs, e.g. `"udp"` or `"stream"`; the
    /// tracer's [`ProbeRtt::probe_kind`] captured at build time.
    probe_kind: &'static str,
}
impl<H: RouteHop> NonEmptyRouteSelector<H> {
    /// Build the selector.
    ///
    /// Each chain's probe supervision future is collected into the
    /// caller-owned [`ProbeFutures`] collector (`probes`) rather than
    /// spawned; the futures are spawned into the server-owned `JoinSet` only
    /// at the commit boundary.
    pub fn new(
        chains: Vec<WeightedRouteChain<H>>,
        tracer: Option<Arc<dyn ProbeRtt<H> + Send + Sync>>,
        active_chains: Option<NonZeroUsize>,
        max_rtt_ratio: Option<f64>,
        cancellation: CancellationToken,
        probes: &mut ProbeFutures,
    ) -> Result<Self, RouteSelectorError> {
        let cum_weight = chains.iter().map(|c| c.weight).sum();
        if cum_weight == 0 {
            return Err(RouteSelectorError::ZeroAccumulatedWeight);
        }
        let cum_weight = NonZeroUsize::new(cum_weight).unwrap();
        let gate = match max_rtt_ratio {
            Some(r) if r.is_finite() && r >= 1.0 => Some(EligibilityGate::new(r)),
            Some(r) => return Err(RouteSelectorError::InvalidMaxRttRatio(r)),
            None => None,
        };

        let active_chains = match active_chains {
            Some(active_chains) => {
                if active_chains.get() > chains.len() {
                    return Err(RouteSelectorError::TooManyActiveChains);
                }
                active_chains
            }
            None => NonZeroUsize::new(chains.len()).unwrap(),
        };

        let chains = chains
            .into_iter()
            .map(|c| GaugedRouteChain::new(c, tracer.clone(), cancellation.clone(), probes))
            .collect::<Arc<[_]>>();
        let score_store = Arc::new(RwLock::new(ScoreStore::new(None, PROBE_ROUND_INTERVAL)));
        Ok(Self {
            chains,
            cum_weight,
            score_store,
            active_chains,
            gate,
            probe_kind: tracer
                .as_ref()
                .map(|tracer| tracer.probe_kind())
                .unwrap_or("unknown"),
        })
    }

    pub fn choose_chain(&self) -> &WeightedRouteChain<H> {
        if self.chains.len() == 1 {
            return self.chains[0].weighted();
        }
        let current_unreachable = self.unreachable_snapshot();
        let cached = self.score_store.read().unwrap().get().cloned();
        let scores = match cached {
            Some(scores) if scores.unreachable.as_ref() == current_unreachable.as_ref() => scores,
            _ => {
                let scores: Arc<[_]> = self.scores().into();
                info!(
                    kind = self.probe_kind,
                    scores = ?ScoresLog(scores.as_ref(), &self.chains),
                    "Calculated scores"
                );
                let sum = scores.iter().map(|(_, s)| *s).sum::<f64>();
                let scores = Scores {
                    scores,
                    sum,
                    unreachable: current_unreachable,
                };
                self.score_store.write().unwrap().set(scores.clone());
                scores
            }
        };
        let mut rng = rand::rng();
        if scores.sum == 0. {
            let reachable: Vec<usize> = scores
                .scores
                .iter()
                .map(|(index, _)| *index)
                .filter(|index| !matches!(self.chains[*index].rtt_slot(), RttSlot::Unreachable))
                .collect();
            let candidates: Vec<usize> = if reachable.is_empty() {
                scores.scores.iter().map(|(index, _)| *index).collect()
            } else {
                reachable
            };
            let i = rng.random_range(0..candidates.len());
            return self.chains[candidates[i]].weighted();
        }
        let r = rng.random_range(0. ..scores.sum);
        let i = pick_weighted(&scores.scores, r);
        self.chains[i].weighted()
    }

    fn unreachable_snapshot(&self) -> Arc<[bool]> {
        self.chains
            .iter()
            .map(|c| matches!(c.rtt_slot(), RttSlot::Unreachable))
            .collect::<Vec<_>>()
            .into()
    }

    fn scores(&self) -> Vec<(usize, f64)> {
        let cum_weight = self.cum_weight.get() as f64;
        let mut scored: Vec<ScoredChain> = self
            .chains
            .iter()
            .enumerate()
            .map(|(index, c)| {
                let rtt = c.rtt_slot();
                let weight = c.weighted().weight as f64 / cum_weight;
                let score = chain_score(weight, c.loss(), rtt);
                ScoredChain { index, score, rtt }
            })
            .collect();
        if let Some(gate) = &self.gate {
            let dropped = gate.retain_eligible(&mut scored);
            if dropped > 0 {
                info!(
                    kind = self.probe_kind,
                    dropped,
                    eligible = scored.len(),
                    max_rtt_ratio = gate.max_ratio,
                    "RTT eligibility gate excluded slower routes"
                );
            }
        }
        let mut scores: Vec<(usize, f64)> =
            scored.into_iter().map(|c| (c.index, c.score)).collect();
        scores.sort_by(|(_, a), (_, b)| b.total_cmp(a));
        scores.truncate(self.active_chains.get());
        scores
    }
}
#[derive(Debug, Error, Clone)]
pub enum RouteSelectorError {
    #[error("Zero accumulated weight with chains")]
    ZeroAccumulatedWeight,
    #[error("The number of active chains is more than the number of chains")]
    TooManyActiveChains,
    #[error("max_rtt_ratio must be finite and >= 1.0, got {0}")]
    InvalidMaxRttRatio(f64),
}

type ScoreStore = TtlCell<Scores>;
#[derive(Debug, Clone)]
struct Scores {
    scores: Arc<[(usize, f64)]>,
    sum: f64,
    /// Reachability at the time the scores were calculated; a later change
    /// invalidates the cached scores instead of waiting for the TTL.
    unreachable: Arc<[bool]>,
}

#[cfg(test)]
mod tests {
    use super::super::route_chain::ProbeTaskState;
    use super::*;
    use std::time::Duration;
    fn chain(weight: usize) -> WeightedRouteChain {
        WeightedRouteChain {
            weight,
            chain: Arc::from(Vec::<HopConfig>::new()),
        }
    }
    fn named_chain(weight: usize, name: &str) -> WeightedRouteChain {
        WeightedRouteChain {
            weight,
            chain: Arc::from([HopConfig::new(
                Some(name.into()),
                "tcp://127.0.0.1:1".parse().unwrap(),
                tokio_chacha20::config::Config::new([7; tokio_chacha20::KEY_BYTES].into()),
                None,
            )
            .unwrap()]),
        }
    }
    #[test]
    fn scores_log_prints_the_chain_names_not_the_indexes() {
        let mut probes = ProbeFutures::new();
        let selector = NonEmptyRouteSelector::new(
            vec![named_chain(1, "tcp1"), named_chain(2, "mptcp1")],
            None::<Arc<dyn ProbeRtt + Send + Sync>>,
            None,
            None,
            CancellationToken::new(),
            &mut probes,
        )
        .unwrap();
        let scores: Arc<[_]> = selector.scores().into();
        let rendered = ScoresLog(scores.as_ref(), &selector.chains).to_string();
        assert!(rendered.contains("tcp1"), "{rendered}");
        assert!(rendered.contains("mptcp1"), "{rendered}");
        assert!(!rendered.contains("(0,"), "{rendered}");
        assert!(!rendered.contains("(1,"), "{rendered}");
    }
    fn selector_with(
        chains: Vec<WeightedRouteChain>,
        active_chains: Option<std::num::NonZeroUsize>,
        max_rtt_ratio: Option<f64>,
    ) -> Result<RouteSelector, RouteSelectorError> {
        let mut probes = ProbeFutures::new();
        RouteSelector::new(
            chains,
            None::<Arc<dyn ProbeRtt + Send + Sync>>,
            active_chains,
            max_rtt_ratio,
            CancellationToken::new(),
            &mut probes,
        )
    }

    #[test]
    fn every_chain_may_be_active_at_once_but_not_one_more() {
        // `active_chains == chains.len()` is the document maximum and must be
        // accepted; one past it is the too-many error.
        let at_max = std::num::NonZeroUsize::new(2);
        assert!(selector_with(vec![chain(1), chain(1)], at_max, None).is_ok());
        let over = std::num::NonZeroUsize::new(3);
        assert!(matches!(
            selector_with(vec![chain(1), chain(1)], over, None),
            Err(RouteSelectorError::TooManyActiveChains)
        ));
    }

    #[test]
    fn a_ratio_of_exactly_one_is_a_valid_gate() {
        // 1.0 means "only the best RTT tier is eligible" and is documented as
        // valid, so the boundary must not be rejected.
        assert!(selector_with(vec![chain(1), chain(1)], None, Some(1.0)).is_ok());
        assert!(matches!(
            selector_with(vec![chain(1), chain(1)], None, Some(0.999)),
            Err(RouteSelectorError::InvalidMaxRttRatio(_))
        ));
        assert!(matches!(
            selector_with(vec![chain(1), chain(1)], None, Some(f64::NAN)),
            Err(RouteSelectorError::InvalidMaxRttRatio(_))
        ));
    }

    #[test]
    fn an_all_zero_weight_selector_is_rejected() {
        assert!(matches!(
            selector_with(vec![chain(0), chain(0)], None, None),
            Err(RouteSelectorError::ZeroAccumulatedWeight)
        ));
    }

    /// `active_chains` truncates the ranked list to the *best* chains: the
    /// ranking is by descending score, so a smaller `active_chains` must
    /// narrow the candidate set to the fastest/lowest-loss chains, never to
    /// the slowest. The shipped configs set `active_chains` (8 and 3) on
    /// multi-chain selectors, so an inverted comparison silently routes every
    /// connection over the worst chains in the set. The sibling gate tests only
    /// exercise a gate that has already dropped the slow chain, so neither the
    /// sort order nor the truncation is visible to them.
    #[test]
    fn the_ranking_keeps_the_best_chains_not_the_worst() {
        let mut probes = ProbeFutures::new();
        let selector = NonEmptyRouteSelector::new(
            vec![chain(1), chain(2), chain(3)],
            None::<Arc<dyn ProbeRtt + Send + Sync>>,
            NonZeroUsize::new(1),
            None,
            CancellationToken::new(),
            &mut probes,
        )
        .unwrap();
        // Equal weights, so the RTT factor alone orders the scores: chain 0 is
        // the fastest and chain 2 the slowest. `set_gauges_for_test` seeds the
        // RFC-6298 estimate, so the effective RTT is twice the sample; the
        // order is what matters and it is preserved.
        selector.chains[0].set_gauges_for_test(Some(Duration::from_millis(10)), Some(0.));
        selector.chains[1].set_gauges_for_test(Some(Duration::from_millis(100)), Some(0.));
        selector.chains[2].set_gauges_for_test(Some(Duration::from_millis(5000)), Some(0.));
        let ranked: Vec<usize> = selector
            .scores()
            .into_iter()
            .map(|(index, _)| index)
            .collect();
        assert_eq!(
            ranked,
            vec![0],
            "active_chains = 1 must keep the highest-scoring chain"
        );
        for _ in 0..200 {
            assert_eq!(
                selector.choose_chain().weight,
                1,
                "only the fastest chain may be selected while active_chains is 1"
            );
        }
    }

    #[test]
    fn a_zero_sum_falls_back_within_the_eligible_set() {
        let mut probes = ProbeFutures::new();
        let selector = NonEmptyRouteSelector::new(
            vec![chain(0), chain(5)],
            None::<Arc<dyn ProbeRtt + Send + Sync>>,
            None,
            Some(1.5),
            CancellationToken::new(),
            &mut probes,
        )
        .unwrap();
        selector.chains[0].set_gauges_for_test(Some(Duration::from_millis(10)), Some(0.));
        selector.chains[1].set_gauges_for_test(Some(Duration::from_millis(5000)), Some(0.));
        for _ in 0..200 {
            assert_eq!(
                selector.choose_chain().weight,
                0,
                "the gate excluded the slow chain; the fallback must not reinstate it"
            );
        }
    }

    #[test]
    fn a_dead_probe_chain_is_excluded_regardless_of_stale_gauges() {
        let mut probes = ProbeFutures::new();
        let selector = NonEmptyRouteSelector::new(
            vec![chain(1), chain(2)],
            None::<Arc<dyn ProbeRtt + Send + Sync>>,
            None,
            Some(1.5),
            CancellationToken::new(),
            &mut probes,
        )
        .unwrap();
        selector.chains[0].set_gauges_for_test(Some(Duration::from_millis(10)), Some(0.));
        selector.chains[0].set_probe_state_for_test(ProbeTaskState::Panicked);
        selector.chains[1].set_gauges_for_test(Some(Duration::from_millis(5000)), Some(0.));
        for _ in 0..200 {
            assert_eq!(
                selector.choose_chain().weight,
                2,
                "the dead-probe chain must never be selected while a healthy one exists"
            );
        }
    }

    #[test]
    fn all_dead_probes_fall_back_to_uniform_selection() {
        let mut probes = ProbeFutures::new();
        let selector = NonEmptyRouteSelector::new(
            vec![chain(1), chain(2)],
            None::<Arc<dyn ProbeRtt + Send + Sync>>,
            None,
            None,
            CancellationToken::new(),
            &mut probes,
        )
        .unwrap();
        selector.chains[0].set_gauges_for_test(Some(Duration::from_millis(10)), Some(0.));
        selector.chains[0].set_probe_state_for_test(ProbeTaskState::CompletedUnexpectedly);
        selector.chains[1].set_gauges_for_test(Some(Duration::from_millis(5000)), Some(0.));
        selector.chains[1].set_probe_state_for_test(ProbeTaskState::JoinFailed);

        let mut saw = [false; 3];
        for _ in 0..5000 {
            let w = selector.choose_chain().weight;
            saw[w] = true;
        }
        assert!(saw[1] && saw[2], "uniform fallback must reach both chains");
    }

    #[test]
    fn a_chain_with_dead_probe_failures_is_excluded_by_the_gate() {
        use super::super::rtt_stats::DEAD_CONSECUTIVE_FAILURES;

        let mut probes = ProbeFutures::new();
        let selector = NonEmptyRouteSelector::new(
            vec![chain(1), chain(2)],
            None::<Arc<dyn ProbeRtt + Send + Sync>>,
            None,
            Some(1.5),
            CancellationToken::new(),
            &mut probes,
        )
        .unwrap();
        selector.chains[0].set_gauges_for_test(Some(Duration::from_millis(10)), Some(0.));
        selector.chains[0].set_probe_failures_for_test(DEAD_CONSECUTIVE_FAILURES);
        selector.chains[1].set_gauges_for_test(Some(Duration::from_millis(5000)), Some(0.));
        for _ in 0..200 {
            assert_eq!(
                selector.choose_chain().weight,
                2,
                "a chain whose probes failed the dead threshold must not be selected"
            );
        }
    }

    #[test]
    fn zero_sum_fallback_avoids_unreachable_chains_when_a_reachable_one_exists() {
        use super::super::rtt_stats::DEAD_CONSECUTIVE_FAILURES;

        let mut probes = ProbeFutures::new();
        let selector = NonEmptyRouteSelector::new(
            vec![chain(1), chain(2)],
            None::<Arc<dyn ProbeRtt + Send + Sync>>,
            None,
            None,
            CancellationToken::new(),
            &mut probes,
        )
        .unwrap();
        selector.chains[0].set_gauges_for_test(Some(Duration::from_millis(10)), Some(1.));
        selector.chains[0].set_probe_failures_for_test(DEAD_CONSECUTIVE_FAILURES);
        selector.chains[1].set_gauges_for_test(Some(Duration::from_millis(5000)), Some(1.));
        for _ in 0..200 {
            assert_eq!(
                selector.choose_chain().weight,
                2,
                "with all scores zero the fallback must stay off the unreachable chain"
            );
        }
    }

    #[test]
    fn cached_scores_refresh_when_a_chain_becomes_unreachable() {
        use super::super::rtt_stats::DEAD_CONSECUTIVE_FAILURES;

        let mut probes = ProbeFutures::new();
        let selector = NonEmptyRouteSelector::new(
            vec![chain(1), chain(2)],
            None::<Arc<dyn ProbeRtt + Send + Sync>>,
            None,
            Some(1.5),
            CancellationToken::new(),
            &mut probes,
        )
        .unwrap();
        selector.chains[0].set_gauges_for_test(Some(Duration::from_millis(10)), Some(0.));
        selector.chains[1].set_gauges_for_test(Some(Duration::from_millis(5000)), Some(0.));
        assert_eq!(selector.choose_chain().weight, 1);
        selector.chains[0].set_probe_failures_for_test(DEAD_CONSECUTIVE_FAILURES);
        for _ in 0..200 {
            assert_eq!(
                selector.choose_chain().weight,
                2,
                "a chain becoming unreachable must invalidate cached scores immediately"
            );
        }
    }

    #[test]
    fn cancelled_probe_is_treated_as_healthy() {
        let mut probes = ProbeFutures::new();
        let selector = NonEmptyRouteSelector::new(
            vec![chain(1), chain(2)],
            None::<Arc<dyn ProbeRtt + Send + Sync>>,
            None,
            Some(1.5),
            CancellationToken::new(),
            &mut probes,
        )
        .unwrap();
        selector.chains[0].set_gauges_for_test(Some(Duration::from_millis(10)), Some(0.));
        selector.chains[0].set_probe_state_for_test(ProbeTaskState::Cancelled);
        selector.chains[1].set_gauges_for_test(Some(Duration::from_millis(5000)), Some(0.));
        for _ in 0..200 {
            assert_eq!(
                selector.choose_chain().weight,
                1,
                "a cancelled probe is healthy; its (better) gauges should win"
            );
        }
    }
}
