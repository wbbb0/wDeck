//! Place the real component inside an offset, fractionally scaled host.
//! The two GridViewport types below come from independent Slint compilations.
use slint::platform::{
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    Platform, PointerEventButton, WindowAdapter, WindowEvent,
};
use slint::{ComponentHandle, Image, LogicalPosition, Rgb8Pixel, SharedPixelBuffer};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};
use wdeck_ui::game_grid::GameGrid;

slint::slint! {
    #[edition = "1.19"]
    import { GameGrid, GridViewport } from "../ui/game-grid.slint";
    import { Cover, Palette } from "../ui/theme.slint";
    export component OffsetHost inherits Window {
        width:1100px;height:600px;
        init => { Palette.u=1.25px; }
        in property <[Cover]> covers;
        callback contact(string,float,float);
        grid:=GameGrid {
            x:137.5px;y:51.25px;width:870px;height:420px;
            items:root.covers;count:root.covers.length;
            columns:5;scroll:0.25;dragging:true;interactive:true;
            gesture(op,px,py)=>{root.contact(op,px,py);}
        }
        public pure function sample() -> GridViewport {return grid.viewport();}
        public pure function card-left() -> float {return grid.entry(1,false).x/Palette.u;}
        public pure function card-top() -> float {return grid.entry(1,false).y/Palette.u;}
    }

    export component ScrollHost inherits Window {
        width:960px;height:426px;
        init => { Palette.u=1px; }
        in property <GridViewport> painted;
        in property <[Cover]> covers;
        in property <int> first;
        in property <float> scroll;
        in property <float> displacement:1;
        private property <float> progress:self.displacement;
        animate progress { duration:220ms; }
        grid:=GameGrid {
            width:root.width;height:root.height;columns:7;
            items:root.covers;count:200;first:root.first;
            pane-y:root.height*(1 - root.progress);
            scroll:root.scroll;painted:root.painted;
        }
        public pure function sample() -> GridViewport {return grid.viewport();}
    }

    export component RingHost inherits Window {
        width:160px;height:200px;background:black;
        in property <bool> pill;
        in property <bool> reduced;
        init => { Palette.u=1px; }
        changed reduced => { Palette.reduced = self.reduced; }
        GameGrid {
            count:1;columns:1;focus-active:true;
            focus-target:{
                x:4px,y:4px,width:root.pill ? 144px : 120px,
                height:root.pill ? 52px : 180px,pill:root.pill,
                shift-x:0px,shift-y:0px,
            };
        }
    }
}

struct Headless(Rc<MinimalSoftwareWindow>, Rc<Cell<Duration>>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }

    fn duration_since_start(&self) -> Duration {
        self.1.get()
    }
}

#[test]
fn replacing_a_distant_grid_window_jumps_only_its_scroll_and_preserves_nearby_easing() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    let clock = Rc::new(Cell::default());
    slint::platform::set_platform(Box::new(Headless(window.clone(), clock.clone()))).unwrap();
    let host = ScrollHost::new().unwrap();
    host.window().set_size(slint::PhysicalSize::new(960, 426));
    host.show().unwrap();
    let mut pixels = vec![Rgb8Pixel::default(); 960 * 426];
    let mut view = GameGrid::default();
    view.resize(960., 426.);
    let mut target = |scroll: f32| {
        view.scroll = scroll;
        let range = view.window(200);
        host.set_first(range.start as i32);
        host.set_scroll(scroll);
        let covers = range
            .map(|index| Cover {
                index: index as i32,
                ..Default::default()
            })
            .collect::<Vec<_>>();
        host.set_covers(Rc::new(slint::VecModel::from(covers)).into());
    };
    let mut paint = |ms| {
        clock.set(Duration::from_millis(ms));
        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, 960);
        });
        let v = host.invoke_sample();
        let row = (v.clip_y + 5. - v.y) / v.line;
        assert!(
            row + 0.001 >= v.first as f32 / 7.,
            "missing leading rows at {ms}: {v:?}"
        );
        assert!(
            row + (v.height - 69.) / v.line <= (v.first + v.count) as f32 / 7. + 0.001,
            "missing trailing rows at {ms}: {v:?}"
        );
        host.set_painted(v.clone());
        v
    };
    target(10.);
    paint(0);
    host.set_displacement(0.);
    for time in (0..=224).step_by(8) {
        assert_eq!(paint(time).scroll, 10.);
    }
    target(0.);
    host.set_displacement(1.);
    for time in (224..=448).step_by(8) {
        let frame = paint(time);
        assert_eq!(frame.scroll, 0.);
        if time == 304 {
            assert!((70. ..490.).contains(&frame.clip_y));
        }
    }
    target(1.);
    paint(448);
    let middle = paint(496).scroll;
    assert!(middle > 0. && middle < 1.);
    target(0.);
    paint(496);
    assert!(paint(544).scroll < middle);
    target(12.);
    assert_eq!(paint(544).scroll, 12.);
}

#[test]
fn featured_ring_finishes_rounding_with_its_resize() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    let clock = Rc::new(Cell::default());
    slint::platform::set_platform(Box::new(Headless(window.clone(), clock.clone()))).unwrap();
    let host = RingHost::new().unwrap();
    host.window().set_size(slint::PhysicalSize::new(160, 200));
    host.show().unwrap();
    let mut frame = vec![Rgb8Pixel::default(); 160 * 200];
    let mut paint = |ms| {
        clock.set(Duration::from_millis(ms));
        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|renderer| {
            renderer.render(&mut frame, 160);
        });
        frame.clone()
    };
    let card = paint(0);
    host.set_pill(true);
    paint(0);
    let middle = paint(48);
    paint(96);
    let pill = paint(145);
    assert!(card != middle && middle != pill && card != pill);
    // The straight edges have stopped. No corner pixels should move afterwards.
    assert!(pill == paint(320), "the corner radius trailed the height");
    host.set_pill(false);
    paint(320);
    paint(368);
    assert!(card == paint(465));
    host.set_reduced(true);
    host.set_pill(true);
    assert!(pill == paint(465));
}

#[test]
fn scrolled_card_and_gesture_share_the_content_origin() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone(), Rc::default()))).unwrap();
    let host = OffsetHost::new().unwrap();
    host.window().set_size(slint::PhysicalSize::new(1100, 600));
    let marker = Rgb8Pixel::new(247, 37, 17);
    let mut pixel = SharedPixelBuffer::<Rgb8Pixel>::new(1, 1);
    pixel.make_mut_slice()[0] = marker;
    let mut covers: Vec<_> = (0..15)
        .map(|index| Cover {
            index,
            ..Default::default()
        })
        .collect();
    covers[1].pix = Image::from_rgb8(pixel);
    host.set_covers(Rc::new(slint::VecModel::from(covers)).into());
    let events = Rc::new(RefCell::new(Vec::new()));
    let capture = events.clone();
    host.on_contact(move |op, x, y| capture.borrow_mut().push((op, x, y)));
    host.show().unwrap();
    let mut frame = vec![Rgb8Pixel::default(); 1100 * 600];
    window.draw_if_needed(|renderer| {
        renderer.render(&mut frame, 1100);
    });

    let v = host.invoke_sample();
    let mut grid = GameGrid::default();
    grid.resize(v.width, v.height);
    grid.scroll = 0.25;
    assert_eq!((v.width, v.height, grid.cols()), (696., 336., 5));
    assert_eq!(host.invoke_card_left(), v.x + v.pitch);
    assert_eq!(host.invoke_card_top(), v.y);
    assert!((v.y - (74. - 0.25 * grid.line())).abs() < 0.001);
    let painted = wdeck_ui::GridViewport {
        width: v.width,
        height: v.height,
        x: v.x,
        y: v.y,
        scroll: v.scroll,
        pitch: v.pitch,
        line: v.line,
        tw: v.tw,
        th: v.th,
        clip_y: v.clip_y,
        first: v.first,
        count: v.count,
    };
    let click = |x: f32, y: f32| {
        let position = LogicalPosition::new(137.5 + x * 1.25, 51.25 + y * 1.25);
        let button = PointerEventButton::Left;
        host.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        host.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        frame[position.y as usize * 1100 + position.x as usize]
    };
    // The clipped part of the card is under the toolbar.
    assert_ne!(click(172., 62.), marker);
    assert!(events.borrow().is_empty());
    assert_eq!(click(172., 90.), marker);
    let events = events.borrow();
    assert_eq!(events.len(), 2);
    for ((op, x, y), expected) in events.iter().zip(["down", "up"]) {
        assert_eq!(op.as_str(), expected);
        assert_eq!((*x, *y), (172., 90.));
        assert_eq!(grid.hit(15, &painted, *x, *y), Some((1, 1)));
    }
}
