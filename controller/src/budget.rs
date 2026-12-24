//! Budgets (Stage 14): there are no defaults. Only what the policy configures (the
//! `[budgets]` of `AGENTS.md` or the user's `policy.toml`) limits a run; with none, a turn runs
//! until the agent is done, and the user can still interrupt it. What a session has spent is
//! counted here and checked between steps, so a turn that reaches a limit stops cleanly, with
//! the last action finished, never cut mid-action.

use std::time::Instant;

use breacher_contracts::{BudgetLeft, Budgets, Usage};

/// What a session has spent so far.
#[derive(Debug, Default)]
pub(crate) struct Spent {
    /// When the session started (or was resumed): the time budget counts from here.
    started: Option<Instant>,
    /// Input and output tokens over every step.
    tokens: u64,
    /// The priced steps' cost, in millionths of a US dollar.
    cost_micro_usd: u64,
    /// Some step's cost isn't known (no price for its model, or its stream was cut): the cost is
    /// a floor, never the whole (D-103).
    cost_unknown: bool,
}

/// A budget that ran out, and the limit it ran into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    /// The session's token budget.
    Tokens(u64),
    /// The session's time budget, in minutes.
    Minutes(u64),
    /// The session's cost budget, in millionths of a US dollar.
    Cost(u64),
    /// The account's cost budget over all its sessions, in millionths of a US dollar.
    AccountCost(u64),
}

impl Stop {
    /// Why the turn stops, in words for the user.
    pub(crate) fn said(&self) -> String {
        let what = match self {
            Self::Tokens(n) => format!("the session budget of {n} tokens is used up"),
            Self::Minutes(n) => format!("the session budget of {n} minutes is used up"),
            Self::Cost(micro) => format!("the session budget of ${} is used up", dollars(*micro)),
            Self::AccountCost(micro) => format!("the account's budget of ${} is used up", dollars(*micro)),
        };
        format!("{what} (the last action finished; raise the budget or start a new session to go on)")
    }
}

/// Millionths of a US dollar as dollars to the cent.
pub(crate) fn dollars(micro_usd: u64) -> String {
    format!("{}.{:02}", micro_usd / 1_000_000, micro_usd / 10_000 % 100)
}

impl Spent {
    /// A session starting (or resuming) now.
    pub(crate) fn start() -> Self {
        Self { started: Some(Instant::now()), ..Self::default() }
    }

    /// A stored session resuming now: its tokens and cost go on from what it had already spent
    /// (`used`, per account, from the store), so quitting and resuming never resets them; only
    /// the time counts from the resume. `None`: what it spent can't be told, so the cost is a
    /// floor.
    pub(crate) fn resume(used: Option<&[breacher_contracts::AccountUsage]>) -> Self {
        let mut spent = Self::start();
        match used {
            Some(rows) => {
                for row in rows {
                    spent.tokens = spent.tokens.saturating_add(row.input_tokens).saturating_add(row.output_tokens);
                    spent.cost_micro_usd = spent.cost_micro_usd.saturating_add(row.cost_micro_usd);
                    if row.unpriced_steps > 0 || row.unknown_steps > 0 {
                        spent.cost_unknown = true;
                    }
                }
            }
            None => spent.cost_unknown = true,
        }
        spent
    }

    /// Adds one think step's usage.
    pub(crate) fn add(&mut self, usage: &Usage) {
        self.tokens = self.tokens.saturating_add(usage.input_tokens).saturating_add(usage.output_tokens);
        match usage.cost_micro_usd {
            Some(cost) => self.cost_micro_usd = self.cost_micro_usd.saturating_add(cost),
            None => self.cost_unknown = true,
        }
    }

    /// Whole minutes since the session started.
    pub(crate) fn minutes(&self) -> u64 {
        self.started.map_or(0, |started| started.elapsed().as_secs() / 60)
    }

    /// What is left of every configured budget. `steps` is what a turn has left (it is the
    /// caller's count); `account_cost` is what the account spent over all its sessions, from the
    /// store, `None` when it can't be told.
    pub(crate) fn left(&self, budgets: &Budgets, steps: Option<u32>, account_cost: Option<u64>) -> BudgetLeft {
        let left = |limit: Option<u64>, used: u64| limit.map(|limit| limit.saturating_sub(used));
        BudgetLeft {
            steps,
            tokens: left(budgets.tokens_per_session.map(|l| l.value), self.tokens),
            minutes: left(budgets.minutes_per_session.map(|l| l.value), self.minutes()),
            cost_micro_usd: left(budgets.cost_per_session.map(|l| l.value), self.cost_micro_usd),
            // Can't be told: nothing shown as left, never a guess of the full budget.
            account_cost_micro_usd: budgets.cost_per_account.map(|limit| match account_cost {
                Some(cost) => limit.value.saturating_sub(cost),
                None => 0,
            }),
            cost_unknown: self.cost_unknown || (budgets.cost_per_account.is_some() && account_cost.is_none()),
        }
    }

    /// The first configured budget that is used up, if one is. Tokens and time first; cost
    /// last, since an unknown cost makes it a floor.
    pub(crate) fn stop(&self, budgets: &Budgets, account_cost: Option<u64>) -> Option<Stop> {
        if let Some(limit) = budgets.tokens_per_session {
            if self.tokens >= limit.value {
                return Some(Stop::Tokens(limit.value));
            }
        }
        if let Some(limit) = budgets.minutes_per_session {
            if self.minutes() >= limit.value {
                return Some(Stop::Minutes(limit.value));
            }
        }
        if let Some(limit) = budgets.cost_per_session {
            if self.cost_micro_usd >= limit.value {
                return Some(Stop::Cost(limit.value));
            }
        }
        if let Some(limit) = budgets.cost_per_account {
            if account_cost.is_some_and(|cost| cost >= limit.value) {
                return Some(Stop::AccountCost(limit.value));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use breacher_contracts::{Limit, RuleOrigin};

    use super::*;

    fn limit<T>(value: T) -> Option<Limit<T>> {
        Some(Limit { value, line: 1, origin: RuleOrigin::Project })
    }

    fn usage(input: u64, output: u64, cost: Option<u64>) -> Usage {
        Usage { input_tokens: input, output_tokens: output, cached_tokens: 0, cost_micro_usd: cost }
    }

    #[test]
    fn a_resumed_session_goes_on_from_what_it_had_spent() {
        let mut row =
            breacher_contracts::AccountUsage::new(breacher_contracts::AccountRef::new("anthropic", "default"));
        row.add(Some(&usage(600, 100, Some(1_500_000))));
        let budgets =
            Budgets { tokens_per_session: limit(1_000), cost_per_session: limit(2_000_000), ..Budgets::default() };
        let spent = Spent::resume(Some(&[row.clone()]));
        assert_eq!(spent.left(&budgets, None, None).tokens, Some(300), "700 already spent");
        assert_eq!(spent.left(&budgets, None, None).cost_micro_usd, Some(500_000));
        assert!(!spent.left(&budgets, None, None).cost_unknown);
        let mut more = spent;
        more.add(&usage(300, 0, Some(0)));
        assert_eq!(more.stop(&budgets, None), Some(Stop::Tokens(1_000)), "resuming never resets it");
        row.add(None);
        assert!(Spent::resume(Some(&[row])).left(&budgets, None, None).cost_unknown, "an unknown step: a floor");
        assert!(Spent::resume(None).left(&budgets, None, None).cost_unknown, "unreadable: a floor");
    }

    #[test]
    fn no_budget_never_stops_and_shows_nothing() {
        let spent = Spent::start();
        assert_eq!(spent.stop(&Budgets::default(), None), None);
        assert!(!spent.left(&Budgets::default(), None, None).any());
        // Spending does nothing without a budget.
        let mut spent = spent;
        spent.add(&usage(1_000_000, 1_000_000, None));
        assert_eq!(spent.stop(&Budgets::default(), None), None);
    }

    #[test]
    fn tokens_stop_at_the_limit_and_the_left_is_shown() {
        let budgets = Budgets { tokens_per_session: limit(100), ..Budgets::default() };
        let mut spent = Spent::start();
        spent.add(&usage(60, 30, Some(1)));
        assert_eq!(spent.stop(&budgets, None), None);
        assert_eq!(spent.left(&budgets, None, None).tokens, Some(10));
        spent.add(&usage(10, 0, Some(1)));
        assert_eq!(spent.stop(&budgets, None), Some(Stop::Tokens(100)));
        assert_eq!(spent.left(&budgets, None, None).tokens, Some(0));
    }

    #[test]
    fn time_stops_at_the_limit() {
        let budgets = Budgets { minutes_per_session: limit(5), ..Budgets::default() };
        let mut spent = Spent { started: Some(Instant::now() - Duration::from_secs(5 * 60)), ..Spent::default() };
        assert_eq!(spent.stop(&budgets, None), Some(Stop::Minutes(5)));
        assert_eq!(spent.left(&budgets, None, None).minutes, Some(0));
        spent.started = Some(Instant::now() - Duration::from_secs(4 * 60));
        assert_eq!(spent.stop(&budgets, None), None);
        assert_eq!(spent.left(&budgets, None, None).minutes, Some(1));
    }

    #[test]
    fn cost_is_a_floor_when_some_step_is_unpriced() {
        let budgets = Budgets { cost_per_session: limit(100), ..Budgets::default() };
        let mut spent = Spent::start();
        spent.add(&usage(1, 1, Some(60)));
        spent.add(&usage(1, 1, None));
        assert!(spent.left(&budgets, None, None).cost_unknown);
        assert_eq!(spent.left(&budgets, None, None).cost_micro_usd, Some(40));
        assert_eq!(
            spent.stop(&budgets, None),
            None,
            "the unknown cost isn't counted as zero, but can't stop it either"
        );
        spent.add(&usage(1, 1, Some(40)));
        assert_eq!(spent.stop(&budgets, None), Some(Stop::Cost(100)));
    }

    #[test]
    fn the_accounts_cost_comes_from_outside() {
        let budgets = Budgets { cost_per_account: limit(1_000), ..Budgets::default() };
        let spent = Spent::start();
        assert_eq!(spent.stop(&budgets, Some(999)), None);
        assert_eq!(spent.left(&budgets, None, Some(999)).account_cost_micro_usd, Some(1));
        assert_eq!(spent.stop(&budgets, Some(1_000)), Some(Stop::AccountCost(1_000)));
        // Can't be told: nothing shown as left, but never stops the run on a guess.
        assert_eq!(spent.left(&budgets, None, None).account_cost_micro_usd, Some(0));
        assert!(spent.left(&budgets, None, None).cost_unknown);
        assert_eq!(spent.stop(&budgets, None), None);
    }

    #[test]
    fn steps_are_the_callers_count() {
        let budgets = Budgets { steps_per_turn: limit(3), ..Budgets::default() };
        let spent = Spent::start();
        assert_eq!(spent.left(&budgets, Some(3), None).steps, Some(3));
        assert_eq!(spent.left(&budgets, Some(0), None).steps, Some(0));
        assert!(spent.left(&budgets, Some(0), None).any());
    }
}
