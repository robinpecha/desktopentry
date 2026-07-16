use super::FocusAttempt;
use super::matching::MatchSpec;

pub fn try_focus(_spec: &MatchSpec, _dry_run: bool) -> FocusAttempt {
	FocusAttempt::Unavailable("backend not implemented yet".to_owned())
}
