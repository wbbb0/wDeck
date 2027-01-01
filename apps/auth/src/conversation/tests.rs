use super::*;
use std::collections::VecDeque;

const OP: Operation = Operation {
    id: [1; 16],
    target: [2; 32],
};

struct Fixture {
    signals: VecDeque<Signal>,
    chosen: Vec<usize>,
    answers: usize,
    result: Status,
    cancelled: usize,
    queries: usize,
}

impl Default for Fixture {
    fn default() -> Self {
        Self {
            signals: VecDeque::new(),
            chosen: vec![],
            answers: 0,
            result: Status::Cancelled,
            cancelled: 0,
            queries: 0,
        }
    }
}

impl Driver for Fixture {
    fn next(&mut self) -> Option<Signal> {
        self.signals.pop_front()
    }
    fn choose(&mut self, index: usize) -> bool {
        self.chosen.push(index);
        true
    }
    fn answer(&mut self, _: &Answer) -> bool {
        self.answers += 1;
        true
    }
    fn cancel(&mut self) -> Status {
        self.cancelled += 1;
        self.result
    }
    fn status(&mut self) -> Status {
        self.queries += 1;
        self.result
    }
}

fn harness() -> (
    Control,
    Fixture,
    mpsc::Receiver<Event>,
    mpsc::SyncSender<Input>,
) {
    let (send, events) = mpsc::sync_channel(EVENT_CAPACITY);
    let (input, receive) = mpsc::sync_channel(1);
    let control = Control {
        events: send,
        input: receive,
        cancel: Arc::new(AtomicBool::new(false)),
        step: Turn {
            generation: 2,
            step: 0,
        },
        pending: Pending::None,
    };
    (control, Fixture::default(), events, input)
}

fn answer(turn: Turn) -> Input {
    Input::Answer(turn, Answer::new("fixture").unwrap())
}

fn simulate(case: &str) -> Status {
    let (mut control, mut driver, events, _input) = harness();
    let mut limit = AUTH_LIMIT;
    match case {
        "challenge" => {
            control.signal(&mut driver, Signal::Identities(vec![42]));
            assert_eq!(driver.chosen, [0]);
            assert!(matches!(events.try_recv(), Ok(Event::Selected(42))));
            control.signal(&mut driver, Signal::Prompt("Test".into(), false));
            let Event::Prompt {
                turn,
                echo_on: false,
                ..
            } = events.try_recv().unwrap()
            else {
                panic!("expected masked prompt")
            };
            assert!(control.input(&mut driver, answer(turn)));
            assert_eq!(driver.answers, 1);
            driver
                .signals
                .extend([Signal::Closed, Signal::Receipt(Status::Complete)]);
        }
        "allowed" => driver.signals.push_back(Signal::Receipt(Status::Complete)),
        "denied" => driver.signals.push_back(Signal::Receipt(Status::Denied)),
        "cancel" => control.cancel.store(true, Ordering::Release),
        "no-agent" => driver.signals.push_back(Signal::Receipt(Status::Desktop)),
        "timeout" => {
            limit = Duration::ZERO;
            driver.result = Status::Unknown;
        }
        "lost" => {
            driver.result = Status::Accepted;
            driver.signals.push_back(Signal::Lost);
        }
        _ => panic!("unknown fixture"),
    }
    let outcome = control.run(&mut driver, limit).unwrap();
    assert_eq!(driver.queries, usize::from(case == "lost"));
    assert_eq!(
        driver.cancelled,
        usize::from(matches!(case, "cancel" | "timeout"))
    );
    outcome
}

#[test]
#[ignore = "invoked only by the isolated developer command"]
fn developer() {
    let case = std::env::var("WDECK_AUTH_FIXTURE").unwrap();
    println!("simulated operation: {:?}", simulate(&case));
}

#[test]
fn scenarios() {
    for (case, expected) in [
        ("challenge", Status::Complete),
        ("allowed", Status::Complete),
        ("denied", Status::Denied),
        ("cancel", Status::Cancelled),
        ("no-agent", Status::Desktop),
        ("timeout", Status::Unknown),
        ("lost", Status::Accepted),
    ] {
        assert_eq!(simulate(case), expected, "{case}");
    }
}

#[test]
fn identities_rounds_and_retry_reject_stale_turns() {
    let (mut control, mut driver, events, _input) = harness();
    control.signal(&mut driver, Signal::Identities(vec![42, 57]));
    let Event::Choose { turn, uids } = events.try_recv().unwrap() else {
        panic!()
    };
    assert_eq!(uids, [42, 57]);
    assert!(control.input(&mut driver, Input::Choose(turn, 2)));
    assert!(control.input(
        &mut driver,
        Input::Choose(
            Turn {
                generation: 1,
                ..turn
            },
            1
        )
    ));
    assert!(control.input(&mut driver, answer(turn)));
    assert!(driver.chosen.is_empty());
    for index in [1, 0] {
        assert!(control.input(&mut driver, Input::Choose(turn, index)));
    }
    assert_eq!(driver.chosen, [1]);
    let mut previous = turn;
    for (i, echo) in [false, true, false].into_iter().enumerate() {
        control.signal(&mut driver, Signal::Notice("Notice".into(), i == 1));
        assert!(matches!(events.try_recv(), Ok(Event::Notice { error, .. }) if error == (i == 1)));
        control.signal(&mut driver, Signal::Prompt("Round".into(), echo));
        let Event::Prompt { turn, echo_on, .. } = events.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(echo_on, echo);
        for candidate in [previous, turn, turn] {
            assert!(control.input(&mut driver, answer(candidate)));
        }
        assert_eq!(driver.answers, i + 1);
        previous = turn;
    }
    assert_eq!(control.signal(&mut driver, Signal::Closed), None);
    assert!(control.input(&mut driver, answer(previous)));
    assert_eq!(driver.answers, 3);
    // A challenge ending successfully cannot confer a successful operation.
    assert_eq!(
        control.signal(&mut driver, Signal::Receipt(Status::Failed)),
        Some(Status::Failed)
    );
}

#[test]
fn malformed_and_unread_prompts_stop_the_challenge() {
    for signal in [
        Signal::Identities(vec![]),
        Signal::Identities(vec![1; 17]),
        Signal::Unsupported,
    ] {
        let (mut control, mut driver, _events, _input) = harness();
        assert_eq!(control.signal(&mut driver, signal), Some(Status::Cancelled));
    }
    let (mut control, mut driver, _events, _input) = harness();
    for _ in 0..EVENT_CAPACITY {
        assert_eq!(
            control.signal(&mut driver, Signal::Notice("n".into(), false)),
            None
        );
    }
    assert_eq!(
        control.signal(&mut driver, Signal::Closed),
        Some(Status::Cancelled)
    );
    assert_eq!(driver.cancelled, 1);
}

#[test]
fn disconnect_after_commit_uses_authoritative_outcome() {
    let (control, mut driver, _events, input) = harness();
    drop(input);
    driver.result = Status::Complete;
    assert_eq!(control.run(&mut driver, AUTH_LIMIT), Ok(Status::Complete));
}

#[test]
fn wrong_binding_stops_input_and_preserves_commit() {
    for (state, expected) in [
        (Status::Cancelled, Err(Unavailable::Later)),
        (Status::Accepted, Ok(Status::Accepted)),
        (Status::Unknown, Ok(Status::Unknown)),
    ] {
        let (control, mut driver, events, _input) = harness();
        driver.result = state;
        driver.signals.push_back(Signal::Unsupported);
        assert_eq!(control.run(&mut driver, AUTH_LIMIT), expected);
        assert!(events.try_recv().is_err());
        assert_eq!(driver.cancelled, 1);
    }
}

#[test]
fn private_input_is_bounded_and_single_line() {
    assert!(Answer::new("").unwrap().is_empty());
    assert!(Answer::new(&"a".repeat(1024)).is_some());
    assert!(Answer::new(&"a".repeat(1025)).is_none());
    assert!(Answer::new("x\0y").is_none());
    assert!(Answer::new("x\ny").is_none());
}

#[test]
fn no_display_no_request_and_one_live_worker() {
    assert!(matches!(start(OP, None), Err(Unavailable::Later)));
    let mut first = spawn(OP, |_| Some(Fixture::default())).unwrap();
    assert!(matches!(
        spawn(OP, |_| Some(Fixture::default())),
        Err(Unavailable::Busy)
    ));
    first.cancel();
    let before = Instant::now();
    while first.try_result().is_none() {
        assert!(before.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(first.try_result().is_none());
    let mut next = spawn(OP, |_| {
        Some(Fixture {
            signals: VecDeque::from([Signal::Receipt(Status::Accepted)]),
            ..Fixture::default()
        })
    })
    .unwrap();
    loop {
        if let Some(result) = next.try_result() {
            assert_eq!(result, Ok(Status::Accepted));
            break;
        }
        assert!(before.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(5));
    }
}
