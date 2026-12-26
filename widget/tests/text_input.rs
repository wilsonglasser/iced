//! A secure input edits through a masked mirror, so what is selected on screen
//! has to be what an edit replaces in the value.
#![allow(missing_docs)]
use iced_test::core::keyboard::key;
use iced_test::core::widget::Id;
use iced_test::core::{Event, Point, Rectangle, mouse};
use iced_test::{Simulator, simulator};
use iced_widget::text_input;

type Ui = Simulator<'static, String>;

fn secure_input(value: &'static str) -> (Ui, Rectangle) {
    let mut ui = simulator(
        text_input("placeholder", value)
            .id("field")
            .secure(true)
            .on_input(|value| value),
    );

    let bounds = ui.find(Id::new("field")).expect("find the input").bounds();

    (ui, bounds)
}

fn press(ui: &mut Ui, position: Point) {
    ui.point_at(position);

    let _ = ui.simulate([Event::Mouse(mouse::Event::ButtonPressed(
        mouse::Button::Left,
    ))]);
}

fn release(ui: &mut Ui) {
    let _ = ui.simulate([Event::Mouse(mouse::Event::ButtonReleased(
        mouse::Button::Left,
    ))]);
}

fn at(bounds: Rectangle, x: f32) -> Point {
    Point::new(bounds.x + x, bounds.center_y())
}

fn click(ui: &mut Ui, position: Point, times: usize) {
    for _ in 0..times {
        press(ui, position);
        release(ui);
    }
}

fn last_value(ui: Ui) -> Option<String> {
    ui.into_messages().last()
}

/// The start of the text, inside it, and past its end.
const SPOTS: [f32; 4] = [6.0, 15.0, 40.0, 200.0];

#[test]
fn backspace_deletes_a_double_or_triple_clicked_password() {
    for value in ["secret", "se cret", "sécret"] {
        for clicks in [2, 3] {
            for x in SPOTS {
                let (mut ui, bounds) = secure_input(value);

                click(&mut ui, at(bounds, x), clicks);
                let _ = ui.tap_key(key::Named::Backspace);

                assert_eq!(
                    last_value(ui).as_deref(),
                    Some(""),
                    "{value:?}, {clicks} clicks at {x}"
                );
            }
        }
    }
}

#[test]
fn typing_replaces_a_double_or_triple_clicked_password() {
    for value in ["secret", "se cret", "sécret"] {
        for clicks in [2, 3] {
            for x in SPOTS {
                let (mut ui, bounds) = secure_input(value);

                click(&mut ui, at(bounds, x), clicks);
                let _ = ui.typewrite("n");

                assert_eq!(
                    last_value(ui).as_deref(),
                    Some("n"),
                    "{value:?}, {clicks} clicks at {x}"
                );
            }
        }
    }
}

#[test]
fn backspace_deletes_a_dragged_password() {
    let (mut ui, bounds) = secure_input("secret");
    let end = at(bounds, bounds.width - 5.0);

    press(&mut ui, at(bounds, 5.0));
    ui.point_at(end);
    let _ = ui.simulate([Event::Mouse(mouse::Event::CursorMoved { position: end })]);
    release(&mut ui);

    let _ = ui.tap_key(key::Named::Backspace);

    assert_eq!(last_value(ui).as_deref(), Some(""));
}
