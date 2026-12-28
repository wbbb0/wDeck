//! Place the real component inside an offset, fractionally scaled host.
//! The two GridViewport types below come from independent Slint compilations.
use slint::platform::{
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    Platform, PointerEventButton, WindowAdapter, WindowEvent,
};
use slint::{ComponentHandle, Image, LogicalPosition, Rgb8Pixel, SharedPixelBuffer};
use std::{cell::RefCell, rc::Rc};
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
}

struct Headless(Rc<MinimalSoftwareWindow>);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn scrolled_card_and_gesture_share_the_content_origin() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).unwrap();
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
