use super::*;
fn route(name: &str) -> Destination {
    Destination {
        key: Key {
            network: name.to_owned(),
            profile: "test".into(),
            target: Target::new(wdeck_proxy::Host::Gateway, 7890).unwrap(),
        },
        name: "test".into(),
        address: "192.0.2.1:7890".into(),
        index: 2,
        link: Link::default(),
    }
}
fn failed(d: &Destination) -> Outcome {
    Outcome::Tested(d.clone(), Some("refused".into()))
}
#[test]
fn confirmation_and_periodic_rechecks_are_not_postponed_by_unrelated_refreshes() {
    let mut state = State::default();
    let t = Instant::now();
    let d = route("a");
    state.accept(failed(&d), t);
    let verify = t + CONFIRM;
    assert!(state.confirmed.is_none());
    for i in 1..10 {
        state.accept(Outcome::Current(d.clone()), t + Duration::from_secs(i));
        assert_eq!(state.next.unwrap().0, verify);
        assert!(state.confirmed.is_none());
    }
    state.accept(failed(&d), verify);
    let warning = state.confirmed.as_ref().unwrap().generation;
    state.accept(Outcome::Current(d.clone()), verify + STABLE);
    assert_eq!(state.next.unwrap().0, verify + PERIOD);
    state.accept(failed(&d), verify + PERIOD);
    assert_eq!(state.confirmed.as_ref().unwrap().generation, warning);
    state.accept(Outcome::Tested(d, None), verify + PERIOD + PERIOD);
    assert!(state.next.is_none() && state.failure.is_none() && state.confirmed.is_none());
}

#[test]
fn fresh_route_rechecks_and_a_recovered_failure_cannot_reuse_old_authority() {
    let mut s = State::default();
    let t = Instant::now();
    let mut d = route("a");
    s.accept(failed(&d), t);
    s.accept(failed(&d), t + CONFIRM);
    let key = s.confirmed.as_ref().unwrap().generation;
    s.accept(Outcome::Unknown, t + CONFIRM + STABLE);
    assert_eq!(s.confirmed.as_ref().unwrap().generation, key);
    d.key.target = Target::new(wdeck_proxy::Host::Mac("02:00:00:00:AA:11".into()), 7890).unwrap();
    s.target.as_mut().unwrap().key.target = d.key.target.clone();
    d.address = "192.0.2.2:7890".into();
    s.accept(failed(&d), t + CONFIRM + PERIOD);
    assert_ne!(s.confirmed.as_ref().unwrap().generation, key);
    assert_eq!(s.failure, Some(t));
    s.accept(failed(&route("b")), t + PERIOD + PERIOD);
    assert!(s.confirmed.is_none());
    s.accept(Outcome::Direct, t + PERIOD + PERIOD);
    assert!(s.failure.is_none() && s.target.is_none() && s.next.is_none());
    s.accept(failed(&d), t + PERIOD + PERIOD + STABLE);
    s.accept(failed(&d), t + PERIOD + PERIOD + STABLE + CONFIRM);
    assert_ne!(s.confirmed.as_ref().unwrap().generation, key);
}

#[test]
fn an_unconfirmed_mac_move_needs_two_failures_at_the_new_address() {
    let mut s = State {
        accepted_epoch: Some(7),
        ..State::default()
    };
    let t = Instant::now();
    let mut d = route("a");
    d.key.target = Target::new(wdeck_proxy::Host::Mac("02:00:00:00:AA:11".into()), 7890).unwrap();
    s.accept(failed(&d), t);
    assert!(s.current(7));
    assert!(!s.current(8));
    d.address = "192.0.2.3:7890".into();
    s.accept(failed(&d), t + CONFIRM);
    assert!(s.confirmed.is_none());
    s.accept(failed(&d), t + CONFIRM * 2);
    let ticket = s.confirmed.as_ref().unwrap().generation;
    d.link.active = "reconnected".into();
    s.accept(failed(&d), t + CONFIRM * 3);
    assert_ne!(s.confirmed.as_ref().unwrap().generation, ticket);
    assert_eq!(s.failure, Some(t + CONFIRM));
    s.network_change();
    assert!(!s.current(7));
}

#[test]
fn sleep_cancels_inflight_and_defers_resume_without_unbounded_unknown_retries() {
    let mut s = State::default();
    let t = Instant::now();
    let (_sender, reply) = bounded(1);
    let stop = Arc::new(AtomicBool::new(false));
    s.flight = Some(Attempt {
        epoch: 1,
        revision: 0,
        stop: stop.clone(),
        reply,
    });
    s.suspend(true, t);
    assert!(stop.load(Ordering::Acquire));
    assert_ne!(s.revision, s.flight.as_ref().unwrap().revision);
    assert!(s.next.is_none());
    s.suspend(false, t + STABLE);
    assert_eq!(s.next.unwrap().0, t + STABLE + STABLE);
    for i in 1..=4 {
        s.accept(Outcome::Unknown, t + CONFIRM * i)
    }
    assert!(s.next.is_none() && s.confirmed.is_none());
}

#[test]
fn connect_only_probe_accepts_loopback_without_a_request_and_detects_refusal() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let ep = Endpoint::try_from(format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let stop = AtomicBool::new(false);
    assert_eq!(reachable(&ep, &stop).unwrap(), Some(true));
    let (s, _) = listener.accept().unwrap();
    assert_eq!(s.peek(&mut [0]).unwrap(), 0);
    drop(listener);
    assert_eq!(reachable(&ep, &stop).unwrap(), Some(false));
    stop.store(true, Ordering::Release);
    assert_eq!(reachable(&ep, &stop).unwrap(), None);
}
