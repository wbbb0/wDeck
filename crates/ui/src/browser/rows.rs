//! A local listing is immutable between Browser::rebuild calls. Keep its
//! identity on the *published* model, never on a tab that may be off screen.
use super::Target;
use crate::{layout::Metrics, model, sync_rows, Line};
use slint::{Model, ModelRc, ModelTracker};
use std::{any::Any, cell::Cell};

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Source {
    pub target: Target,
    pub width: f32,
    pub height: f32,
    pub scale: f32,
    pub metrics: Metrics,
}

// Only this module can update the underlying VecModel. Other publishers
// see an unknown model in sync_rows and replace it, dropping the stamp too.
struct FileRows {
    source: Source,
    offset: Cell<usize>,
    lines: ModelRc<Line>,
}

impl Model for FileRows {
    type Data = Line;
    fn row_count(&self) -> usize {
        self.lines.row_count()
    }
    fn row_data(&self, row: usize) -> Option<Line> {
        self.lines.row_data(row)
    }
    fn model_tracker(&self) -> &dyn ModelTracker {
        self.lines.model_tracker()
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub(crate) fn sync(
    current: ModelRc<Line>,
    source: Source,
    offset: usize,
    count: usize,
    mut build: impl FnMut(usize) -> Line,
) -> ModelRc<Line> {
    let range = offset..offset + count;
    let Some(old) = current
        .as_any()
        .downcast_ref::<FileRows>()
        .filter(|old| old.source == source)
    else {
        return ModelRc::new(FileRows {
            source,
            offset: Cell::new(offset),
            lines: model(range.map(build).collect()),
        });
    };
    let first = old.offset.get();
    if offset != first || count != old.row_count() {
        // Snapshot the overlap before any write, including on reverse scroll.
        let items = range
            .map(|i| {
                i.checked_sub(first)
                    .and_then(|slot| old.row_data(slot))
                    .unwrap_or_else(|| build(i))
            })
            .collect();
        sync_rows(old.lines.clone(), items, |_| {
            unreachable!("file rows own a VecModel")
        });
        old.offset.set(offset);
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{browser::Browser, images::Cache, panel::Pane, Deck, Palette, SheetData};
    use slint::{
        platform::{software_renderer::MinimalSoftwareWindow, Platform, WindowAdapter},
        ComponentHandle,
    };
    use std::rc::Rc;
    use wdeck_protocol::{Command, Item, Listing, Nav, Role};

    struct Headless;
    impl Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(MinimalSoftwareWindow::new(
                slint::platform::software_renderer::RepaintBufferType::ReusedBuffer,
            ))
        }
    }

    fn deck() -> Deck {
        let w = Deck::new().unwrap();
        w.window().set_size(slint::PhysicalSize::new(1920, 1080));
        w.global::<Palette>().set_u(2.);
        w
    }

    fn load(tab: &mut Browser, name: &str, start: usize) {
        let Command::Browse(req) = tab.request(0, start, None) else {
            unreachable!()
        };
        tab.receive(Listing {
            path: req.path,
            browser: req.browser,
            serial: req.serial,
            start,
            total: start + 96,
            entries: (0..96)
                .map(|i| Item {
                    name: format!("{name}-{i:03}"),
                    path: i.to_string().into(),
                    size: Some(1024 + i),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });
        tab.panel.index = 30;
    }

    fn publish(tab: &mut Browser, w: &Deck, cache: &mut Cache) -> SheetData {
        let source = tab.reusable_listing(Role::Files).unwrap();
        let data = tab
            .panel
            .render_pane(cache, w, false, true, 0, Pane::Files(source));
        w.set_data(data.clone());
        data
    }

    #[test]
    fn published_window_follows_the_output_not_the_tab() {
        slint::platform::set_platform(Box::new(Headless)).unwrap();
        let w = deck();
        let reference = deck();
        let mut cache = Cache::new();
        let mut a = Browser::ordinary("/a".into());
        let mut b = Browser::ordinary("/b".into());
        load(&mut a, "a", 0);
        load(&mut b, "b", 0);
        let first = publish(&mut a, &w, &mut cache);
        let other = publish(&mut b, &w, &mut cache);
        assert_eq!(first.offset, other.offset);
        assert_ne!(first.lines.row_data(0), other.lines.row_data(0));
        let back = publish(&mut a, &w, &mut cache);
        assert!(back.lines.iter().eq(first.lines.iter()));
        // The detached first model can exercise construction counts without
        // touching the live output or keeping counters on the render path.
        let source = first
            .lines
            .as_any()
            .downcast_ref::<FileRows>()
            .unwrap()
            .source;
        let count = first.lines.row_count();
        let start = first.offset as usize;
        let mut built = Vec::new();
        let mut lines = first.lines;
        for offset in [start, start + 1, start] {
            lines = sync(lines, source, offset, count, |index| {
                built.push(index);
                Line::default()
            });
        }
        assert_eq!(built, [start + count, start]);
        assert!(a.reusable_listing(Role::Import).is_none());
        let mut delegated = Browser {
            path: "/a".into(),
            ..Default::default()
        };
        load(&mut delegated, "a", 0);
        assert!(delegated.reusable_listing(Role::Files).is_none());
        load(&mut a, "refreshed", 0);
        let refreshed = publish(&mut a, &w, &mut cache);
        assert_eq!(refreshed.offset, back.offset);
        assert_ne!(refreshed.lines.row_data(0), back.lines.row_data(0));
        let mut full = crate::Panel::new(a.panel.page.clone());
        full.index = 30;
        reference.set_data(full.render(&mut cache, &reference, false, true, 0));
        for dy in [
            1., 12., 57., 167., -88., -13., -170., 5000., -5000., 18., -4.,
        ] {
            a.scroll(dy);
            full.pan(dy, true);
            let actual = publish(&mut a, &w, &mut cache);
            let expected = full.render(&mut cache, &reference, false, true, 0);
            assert_eq!(actual.lines, refreshed.lines);
            assert_eq!(
                (actual.focus, actual.offset, actual.scroll, actual.ease),
                (
                    expected.focus,
                    expected.offset,
                    expected.scroll,
                    expected.ease
                )
            );
            assert!(
                actual.lines.iter().eq(expected.lines.iter()),
                "scroll by {dy}"
            );
            reference.set_data(expected);
        }
        a.filter = "paged".into();
        assert!(a.reusable_listing(Role::Files).is_none());
        a.filter.clear();
        load(&mut a, "paged", 96);
        let paged = publish(&mut a, &w, &mut cache);
        assert!(paged.lines.row_data(0).unwrap().title.starts_with("paged-"));
        w.global::<Palette>().set_u(1.25);
        let scaled = publish(&mut a, &w, &mut cache);
        assert_ne!(scaled.lines, paged.lines);
        w.set_data(Default::default());
        let restored = publish(&mut a, &w, &mut cache);
        assert_ne!(restored.lines, scaled.lines);
        assert!(restored.lines.iter().eq(scaled.lines.iter()));
        a.panel.step(Nav::Down);
        let generic = a.panel.render(&mut cache, &w, false, true, 0);
        assert!(generic.lines.as_any().is::<slint::VecModel<Line>>());
        w.set_data(generic);
        assert_ne!(publish(&mut a, &w, &mut cache).lines, restored.lines);
    }
}
