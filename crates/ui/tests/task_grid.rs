//! Measure the same geometry used to paint and hit-test the task grid.
use slint::platform::{
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    Platform, WindowAdapter,
};
use std::rc::Rc;

slint::slint! {
    #[edition = "1.19"]
    import {TaskGrid,TaskFrame,TaskPose,TaskHit,TaskLayout} from "../ui/task-grid.slint";
    import {Palette} from "../ui/theme.slint";
    export component GridHost inherits Window {
        init => { Palette.u=1.25px; }
        public pure function layout(scroll:float) -> TaskLayout {
            return TaskGrid.layout(1200px,675px,67.5px,scroll,0px,7);
        }
        public pure function sample(g:TaskLayout, i:int, p:float, to-grid:bool, start:TaskFrame) -> TaskPose {
            return TaskGrid.pose(g,i,p,to-grid,17,"app",start);
        }
        public pure function hit(f:TaskFrame, current:TaskFrame, px:length, py:length) -> TaskHit {
            return TaskGrid.hit(f,current,px,py);
        }
    }
}

struct Headless;
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer))
    }
}

#[test]
fn retarget_reverse_clip_and_hit_the_last_painted_frame() {
    slint::platform::set_platform(Box::new(Headless)).unwrap();
    let host = GridHost::new().unwrap();
    let grid = host.invoke_layout(0.);
    let at = |i, p| host.invoke_sample(grid.clone(), i, p, true, TaskFrame::default());
    let screen = at(0, 0.);
    let card = at(0, 1.);
    assert_eq!((screen.width, screen.height), (1200., 675.));
    assert_eq!(
        (card.x, card.y, card.width, card.height),
        (40., 7.5, 360., 246.25)
    );
    let clipped = host.invoke_layout(0.5);
    let partial = host.invoke_sample(clipped.clone(), 0, 1., true, TaskFrame::default());
    assert_eq!(partial.y, 7.5 - 303.75 / 2.);
    assert_eq!(partial.height, card.height);
    assert_eq!(partial.clip_bottom, 607.5);
    let lower = host.invoke_sample(clipped.clone(), 6, 1., true, TaskFrame::default());
    assert!(lower.y < lower.clip_bottom && lower.y + lower.height > lower.clip_bottom);
    assert_eq!(lower.height, card.height);
    for phase in [0.25, 0.5, 0.75] {
        let frame = TaskFrame {
            serial: 17,
            task: "app".into(),
            index: 0,
            grid: grid.clone(),
            valid: true,
            moving: true,
            phase,
            pose: at(0, phase),
        };
        let expanding = host.invoke_sample(grid.clone(), 0, phase, false, TaskFrame::default());
        assert_eq!(expanding, frame.pose);
        for (dest, index) in [
            (grid.clone(), 2),
            (clipped.clone(), 0),
            (clipped.clone(), 6),
        ] {
            let from =
                |p, forward| host.invoke_sample(dest.clone(), index, p, forward, frame.clone());
            assert_eq!(from(phase, true), frame.pose);
            assert_eq!(from(phase, false), frame.pose);
            assert_eq!(from(0., false), screen);
            let endpoint = host.invoke_sample(dest.clone(), index, 1., true, TaskFrame::default());
            assert_eq!(from(1., true), endpoint);
        }
        for index in [-1, 9] {
            let lost = host.invoke_sample(grid.clone(), index, 1., true, frame.clone());
            assert_eq!(lost.alpha, 0.);
            assert_eq!((lost.x, lost.y), (frame.pose.x, frame.pose.y));
        }
        let mut stale = frame.clone();
        stale.serial += 1;
        assert_eq!(
            host.invoke_sample(grid.clone(), 1, phase, true, stale.clone()),
            at(1, phase)
        );
        let hit = |live: &TaskFrame, x, y| host.invoke_hit(frame.clone(), live.clone(), x, y);
        assert!(hit(&frame, 55., 22.).blocked);
        assert!(hit(&frame, frame.pose.x + 80., frame.pose.y + 90.).blocked);
        assert!(hit(&stale, 1070., 520.).blocked);
        stale.serial = frame.serial;
        stale.grid.revision += 1;
        assert!(hit(&stale, 1070., 520.).blocked);
        stale.grid = clipped.clone();
        assert!(hit(&stale, 1070., 520.).blocked);
        let visible = hit(&frame, 1150., 535.);
        assert!(!visible.blocked);
        assert_eq!(visible.index, 5);
        assert!(hit(&frame, 1150., 618.).blocked);
    }
    let static_grid = TaskFrame {
        valid: true,
        grid: clipped,
        ..Default::default()
    };
    let hit = |x, y| host.invoke_hit(static_grid.clone(), static_grid.clone(), x, y);
    assert_eq!(hit(80., 10.).index, 0);
    assert_eq!(hit(80., 598.).index, 6);
    assert!(hit(375., 480.).close);
    assert!(hit(80., 608.).blocked);
}
