use matchmaking_core::*;
use MatchStatus::*;

fn ctx(current: MatchStatus, eligible: bool) -> TransitionContext {
    TransitionContext { current, eligible, a: Interest::Unknown, b: Interest::Unknown, outcome: None }
}
fn go(c: &TransitionContext, to: MatchStatus) -> Result<TransitionPlan, String> {
    validate_transition(c, to, &TransitionRequest::default())
}

#[test]
fn happy_path_walks_the_whole_pipeline() {
    let mut c = ctx(Recommended, true);
    for next in [Reviewed, Approved, IntroductionProposed] {
        go(&c, next).unwrap();
        c.current = next;
    }
    c.a = Interest::Interested;
    c.b = Interest::Interested;
    for next in [BothInterested, ContactExchanged, Conversation, Meeting, Feedback] {
        go(&c, next).unwrap();
        c.current = next;
    }
    // feedback can lead to another meeting, or be closed with an outcome
    assert!(go(&c, Meeting).is_ok());
    assert!(go(&c, Closed).is_err(), "closing needs an outcome");
    let req = TransitionRequest { outcome: Some(Outcome::RelationshipFormed), ..Default::default() };
    assert_eq!(validate_transition(&c, Closed, &req).unwrap().outcome, Some(Outcome::RelationshipFormed));
}

#[test]
fn invalid_jumps_and_terminal_states_are_refused() {
    assert!(go(&ctx(Recommended, true), Meeting).is_err());
    assert!(go(&ctx(Approved, true), Reviewed).is_err(), "no going backwards");
    for t in [Closed, Declined, Stopped] {
        assert!(t.allowed_next().is_empty() && t.is_terminal());
        let e = go(&ctx(t, true), Reviewed).unwrap_err();
        assert!(e.contains("finished"), "{e}");
    }
    // a rejection can be reconsidered
    assert!(go(&ctx(Rejected, true), Reviewed).is_ok());
    assert!(go(&ctx(Rejected, true), Approved).is_err());
}

#[test]
fn every_pipeline_stage_can_reach_a_terminal_state_and_stages_are_ordered() {
    for (i, s) in MatchStatus::PIPELINE.iter().enumerate() {
        assert_eq!(s.stage(), Some(i));
        assert!(!s.is_terminal());
        // walk any path of allowed moves: it must end (no cycles except Feedback<->Meeting, which can also close/stop)
        let mut seen = vec![*s];
        let mut cur = *s;
        let mut steps = 0;
        while !cur.is_terminal() && steps < 30 {
            let next = *cur.allowed_next().last().unwrap(); // last option is always the "exit" direction
            seen.push(next);
            cur = next;
            steps += 1;
        }
        assert!(cur.is_terminal(), "{:?} never terminates: {seen:?}", s);
    }
}

#[test]
fn overrides_are_required_for_excluded_pairs_and_recorded() {
    let excluded = ctx(Recommended, false);
    let e = go(&excluded, Approved).unwrap_err();
    assert!(e.contains("override"), "{e}");
    let blank = TransitionRequest { override_reason: Some("  ".into()), ..Default::default() };
    assert!(validate_transition(&excluded, Approved, &blank).is_err());
    let ok = TransitionRequest { override_reason: Some("Both families know each other; city rule is outdated".into()), ..Default::default() };
    assert!(validate_transition(&excluded, Approved, &ok).unwrap().override_used);
    // identified -> recommended for an excluded pair also needs it; rejecting never does
    assert!(go(&ctx(Identified, false), Recommended).is_err());
    assert!(go(&ctx(Identified, false), Rejected).is_ok());
    // an eligible pair needs no override and none is recorded even if one is typed
    let plan = validate_transition(&ctx(Recommended, true), Approved, &ok).unwrap();
    assert!(!plan.override_used);
}

#[test]
fn responses_drive_the_introduction() {
    use Interest::*;
    assert_eq!(apply_responses(IntroductionProposed, Interested, Unknown), None);
    assert_eq!(apply_responses(IntroductionProposed, Interested, Interested), Some(MatchStatus::BothInterested));
    assert_eq!(apply_responses(IntroductionProposed, Interested, NotInterested), Some(MatchStatus::Declined));
    assert_eq!(apply_responses(BothInterested, Interested, NotInterested), Some(MatchStatus::Declined));
    assert_eq!(apply_responses(BothInterested, Interested, Interested), None);
    assert_eq!(apply_responses(Approved, Interested, Interested), None, "responses only count during an introduction");
    assert!(can_record_responses(IntroductionProposed) && !can_record_responses(Approved));
    // BothInterested cannot be set by hand without two yes answers
    let c = ctx(IntroductionProposed, true);
    assert!(go(&c, BothInterested).is_err());
}

#[test]
fn outcomes_text_limits_and_serialization() {
    assert!(can_record_outcome(Conversation) && !can_record_outcome(Approved));
    let long = TransitionRequest { reason: Some("x".repeat(MAX_TEXT_FOR_TEST + 1)), ..Default::default() };
    assert!(validate_transition(&ctx(Recommended, true), Rejected, &long).is_err());
    assert_eq!(serde_json::to_string(&IntroductionProposed).unwrap(), "\"introduction_proposed\"");
    for s in MatchStatus::PIPELINE {
        assert_eq!(s.as_str().parse::<MatchStatus>().unwrap(), s, "string form round-trips");
    }
    assert!("nonsense".parse::<MatchStatus>().is_err());
    assert_eq!("married".parse::<Outcome>().unwrap(), Outcome::Married);
    assert_eq!("not_interested".parse::<Interest>().unwrap(), Interest::NotInterested);
}
const MAX_TEXT_FOR_TEST: usize = 2000;

#[test]
fn refusals_follow_the_locale() {
    use matchmaking_core::{validate_transition_for, Locale, TransitionRequest};
    let finished = ctx(Closed, true);
    let en = validate_transition_for(&finished, Approved, &TransitionRequest::default(), Locale::En).unwrap_err();
    let fa = validate_transition_for(&finished, Approved, &TransitionRequest::default(), Locale::Fa).unwrap_err();
    assert!(en.contains("cannot move"));
    assert!(fa.contains("«بسته‌شده»") && fa.contains("پایان یافته"));
    assert_eq!(validate_transition(&finished, Approved, &TransitionRequest::default()).unwrap_err(), en);
}

#[test]
fn agents_can_recommend_review_and_approve_eligible_pairs_without_overrides() {
    use matchmaking_core::autonomy::Actor;
    let agent = Actor::agent_deterministic();
    for (from, to) in [(Approved, IntroductionProposed), (Identified, Recommended), (Recommended, Reviewed), (Recommended, Approved), (Reviewed, Approved)] {
        assert!(validate_transition_by(agent, &ctx(from, true), to, &TransitionRequest::default()).is_ok());
        assert!(validate_transition_by(agent, &ctx(from, false), to, &TransitionRequest::default()).is_err());
        let req = TransitionRequest { override_reason: Some("Known family".into()), ..Default::default() };
        assert_eq!(validate_transition_by(agent, &ctx(from, false), to, &req).is_ok(), matches!(to, Recommended | Approved));
        assert!(validate_transition_by(agent, &ctx(from, true), to, &req).is_err());
    }
    for from in MatchStatus::PIPELINE.into_iter().chain([Rejected, Declined, Closed, Stopped]) {
        for to in [Rejected, IntroductionProposed, BothInterested, ContactExchanged] {
            if from != Approved || to != IntroductionProposed {
                assert!(validate_transition_by(agent, &ctx(from, true), to, &TransitionRequest::default()).is_err());
            }
        }
    }
    // Phase 7: the agent may stop a match after contact, and close one that already has an outcome.
    for from in [ContactExchanged, Conversation, Meeting, Feedback] {
        assert!(validate_transition_by(agent, &ctx(from, true), Stopped, &TransitionRequest::default()).is_ok(), "{from:?}");
        assert!(validate_transition_by(agent, &ctx(from, false), Stopped, &TransitionRequest::default()).is_ok(), "{from:?}");
    }
    let mut closed = ctx(Feedback, true);
    assert!(validate_transition_by(agent, &closed, Closed, &TransitionRequest::default()).is_err(), "closing needs an outcome");
    closed.outcome = Some(Outcome::FirstMeeting);
    assert!(validate_transition_by(agent, &closed, Closed, &TransitionRequest::default()).is_ok());
    assert!(validate_transition_by(agent, &ctx(Identified, true), Closed, &TransitionRequest::default()).is_err());
    assert!(validate_transition_by(agent, &ctx(Rejected, true), Reviewed, &TransitionRequest::default()).is_err());
    let req = TransitionRequest { outcome: Some(Outcome::Married), ..Default::default() };
    assert!(validate_transition_by(agent, &ctx(Identified, true), Recommended, &req).is_err());
    assert!(validate_transition_by(agent, &closed, Closed, &req).is_err(), "an outcome is recorded through its own tool");
    assert!(validate_transition_by(Actor::Matchmaker, &ctx(Rejected, true), Reviewed, &TransitionRequest::default()).is_ok());
}

#[test]
fn agent_rejections_require_a_reason_and_preserve_lifecycle_limits() {
    use matchmaking_core::{autonomy::Actor, Locale};
    let agent = Actor::Agent { run_id: 42 };
    let request = TransitionRequest { reason: Some("  Incompatible expectations  ".into()), ..Default::default() };
    for from in MatchStatus::PIPELINE.into_iter().chain([Rejected, Declined, Closed, Stopped]) {
        for eligible in [true, false] {
            let result = validate_transition_by(agent, &ctx(from, eligible), Rejected, &request);
            assert_eq!(result.is_ok(), from.allowed_next().contains(&Rejected), "{from:?}");
            if let Ok(plan) = result {
                assert_eq!(plan.reason.as_deref(), Some("Incompatible expectations"));
                assert!(!plan.override_used);
            }
        }
    }
    for reason in [None, Some("  ".into()), Some("ی".repeat(matchmaking_core::lifecycle::MAX_TEXT + 1))] {
        let req = TransitionRequest { reason, ..Default::default() };
        assert!(validate_transition_by(agent, &ctx(Reviewed, true), Rejected, &req).is_err());
    }
    for req in [
        TransitionRequest { override_reason: Some("Human override".into()), ..request.clone() },
        TransitionRequest { outcome: Some(Outcome::Married), ..request.clone() },
    ] {
        assert!(validate_transition_by(agent, &ctx(Reviewed, false), Rejected, &req).is_err());
    }
    let error = validate_transition_by_for(agent, &ctx(Reviewed, true), Rejected, &TransitionRequest::default(), Locale::Fa).unwrap_err();
    assert!(error.contains("دلیل"));
    assert!(validate_transition_by(Actor::Matchmaker, &ctx(Reviewed, true), Rejected, &TransitionRequest::default()).is_ok());
    assert!(validate_transition_by(agent, &ctx(Identified, true), Approved, &TransitionRequest::default()).is_err());
}

#[test]
fn agent_override_reasons_count_trimmed_unicode_characters() {
    use matchmaking_core::autonomy::Actor;
    for (from, to) in [(Approved, IntroductionProposed), (Identified, Recommended), (Recommended, Approved), (Reviewed, Approved)] {
        for (reason, valid) in [("", false), ("  ab  ", false), ("  یا  ", false), ("  بله  ", true), ("yes", true)] {
            let req = TransitionRequest { override_reason: Some(reason.into()), ..Default::default() };
            let result = validate_transition_by(Actor::Agent { run_id: 8 }, &ctx(from, false), to, &req);
            assert_eq!(result.is_ok(), valid && to != IntroductionProposed, "{from:?} {to:?} {reason}");
            if let Ok(plan) = result { assert!(plan.override_used); }
        }
        let req = TransitionRequest { override_reason: Some("x".repeat(matchmaking_core::lifecycle::MAX_TEXT + 1)), ..Default::default() };
        assert!(validate_transition_by(Actor::agent_deterministic(), &ctx(from, false), to, &req).is_err());
    }
}

#[test]
fn closed_is_reachable_from_every_post_contact_stage_once_an_outcome_exists() {
    use matchmaking_core::autonomy::Actor;
    let agent = Actor::Agent { run_id: 9 };
    for from in [ContactExchanged, Conversation, Meeting, Feedback] {
        assert!(from.allowed_next().contains(&Closed), "{from:?} cannot close");
        // No outcome yet: refused, even though the stage allows the move.
        let mut c = ctx(from, true);
        assert!(
            validate_transition_by(agent, &c, Closed, &TransitionRequest::default()).is_err(),
            "{from:?} closed without an outcome"
        );
        // The fallback outcome is recorded honestly, then the match closes.
        c.outcome = Some(Outcome::Unknown);
        assert!(
            validate_transition_by(agent, &c, Closed, &TransitionRequest::default()).is_ok(),
            "{from:?} could not close with an outcome"
        );
    }
    // Closed stays terminal for everyone.
    assert!(Closed.is_terminal() && Closed.allowed_next().is_empty());
    let mut closed = ctx(Feedback, true);
    closed.outcome = Some(Outcome::Unknown);
    assert!(validate_transition_by(agent, &closed, Closed, &TransitionRequest::default()).is_ok());
    assert!(validate_transition_by(agent, &ctx(Closed, true), Closed, &TransitionRequest::default()).is_err());
}
