use libwayshot::region::LogicalRegion;
use wayland_client::Connection;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::wl_keyboard;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;

use super::state::AppData;
use super::state::KeyPointerError;
use crate::utils::{get_keymap_as_file, init_xkb_objects};

use std::os::fd::AsFd;

use calloop::{
    EventLoop,
    channel::{self, Channel, Sender},
};
use calloop_wayland_source::WaylandSource;

use crate::eis_server::EisRegion;
use crate::utils::InputRequest;

#[derive(Debug)]
pub struct RemoteControl {
    pub sender: Sender<InputRequest>,
}

impl RemoteControl {
    pub fn init(region: EisRegion, outputs: Vec<LogicalRegion>) -> Self {
        let (sender, receiver) = channel::channel();
        std::thread::spawn(move || {
            let _ = remote_loop(receiver, region, outputs);
        });
        Self { sender }
    }

    pub fn stop(&self) {
        let _ = self.sender.send(InputRequest::Exit);
    }
}

pub fn remote_loop(
    receiver: Channel<InputRequest>,
    region: EisRegion,
    outputs: Vec<LogicalRegion>,
) -> Result<(), KeyPointerError> {
    // Create a Wayland connection by connecting to the server through the
    // environment-provided configuration.
    let conn = Connection::connect_to_env().map_err(|_| {
        KeyPointerError::InitFailedConnection("Cannot create connection".to_string())
    })?;

    // Retrieve the WlDisplay Wayland object from the connection. This object is
    // the starting point of any Wayland program, from which all other objects will
    // be created.
    let display = conn.display();

    let (globals, mut event_queue) = registry_queue_init::<AppData>(&conn)?; // We just need the

    let qh = event_queue.handle();
    let seat = globals.bind::<WlSeat, _, _>(&qh, 7..=9, ())?;
    let virtual_keyboard_manager =
        globals.bind::<ZwpVirtualKeyboardManagerV1, _, _>(&qh, 1..=1, ())?;

    let virtual_keyboard = virtual_keyboard_manager.create_virtual_keyboard(&seat, &qh, ());
    let (xkb_context, xkb_keymap, xkb_state) = init_xkb_objects();
    let (file, size) = get_keymap_as_file(&xkb_state);
    virtual_keyboard.keymap(wl_keyboard::KeymapFormat::XkbV1.into(), file.as_fd(), size);

    let virtual_pointer_manager =
        globals.bind::<ZwlrVirtualPointerManagerV1, _, _>(&qh, 1..=2, ())?;
    let pointer = virtual_pointer_manager.create_virtual_pointer(Some(&seat), &qh, ());
    // Create an event queue for our event processing
    // An get its handle to associated new objects to it

    // Create a wl_registry object by sending the wl_display.get_registry request
    // This method takes two arguments: a handle to the queue the newly created
    // wl_registry will be assigned to, and the user-data that should be associated
    // with this registry (here it is () as we don't need user-data).
    let _registry = display.get_registry(&qh, ());
    let keyboard = seat.get_keyboard(&qh, ());
    let mut data = AppData::new(
        virtual_keyboard,
        pointer,
        xkb_context,
        xkb_keymap,
        xkb_state,
        region.x,
        region.y,
        region.width,
        region.height,
    );
    let _ = event_queue.roundtrip(&mut data);
    keyboard.release();

    let mut event_loop: EventLoop<AppData> =
        EventLoop::try_new().expect("Failed to initialize the event loop");

    WaylandSource::new(conn, event_queue)
        .insert(event_loop.handle())
        .expect("Failed to init wayland source");

    let signal = event_loop.get_signal();
    // At this point everything is ready, and we just need to wait to receive the events
    // from the wl_registry, our callback will print the advertized globals.

    event_loop
        .handle()
        .insert_source(receiver, move |event, _, app_state| {
            let channel::Event::Msg(message) = event else {
                return;
            };
            match message {
                InputRequest::PointerMotion { dx, dy } => app_state.notify_pointer_motion(dx, dy),
                InputRequest::PointerMotionAbsolute { x, y } => {
                    let (x, y) = visible_position(&outputs, x, y);
                    app_state.notify_pointer_motion_absolute(x, y)
                }
                InputRequest::PointerButton { button, state } => {
                    app_state.notify_pointer_button(button, state)
                }
                InputRequest::PointerAxis { dx, dy, finish } => {
                    app_state.notify_pointer_axis(dx, dy, finish)
                }
                InputRequest::PointerAxisDiscrete { axis, steps } => {
                    app_state.notify_pointer_axis_discrete(axis, steps)
                }
                InputRequest::KeyboardKeycode { keycode, state } => {
                    app_state.notify_keyboard_keycode(keycode, state)
                }
                InputRequest::KeyboardKeysym { keysym, state } => {
                    app_state.notify_keyboard_keysym(keysym, state)
                }
                InputRequest::TouchDown { slot, x, y } => {
                    app_state.notify_touch_down(slot, x, y);
                }
                InputRequest::TouchMotion { slot, x, y } => {
                    app_state.notify_touch_motion(slot, x, y);
                }
                InputRequest::TouchUp { slot } => {
                    app_state.notify_touch_up(slot);
                }
                InputRequest::Exit => {
                    app_state.notify_pointer_button_clear();
                    signal.stop();
                }
            }
        })
        .expect("Error during event loop");

    event_loop
        .run(std::time::Duration::from_millis(20), &mut data, |_data| {})
        .expect("Error during event loop");

    Ok(())
}

fn visible_position(outputs: &[LogicalRegion], x: f64, y: f64) -> (f64, f64) {
    // Keep the requested column when possible so moving above a shorter
    // output stops at its top edge instead of jumping to a taller neighbor.
    let (px, py) = (x.round() as i64, y.round() as i64);
    outputs
        .iter()
        .filter_map(|output| {
            let bounds = output.inner;
            if bounds.size.width == 0 || bounds.size.height == 0 {
                return None;
            }
            let left = i64::from(bounds.position.x);
            let top = i64::from(bounds.position.y);
            Some((
                px.clamp(left, left + i64::from(bounds.size.width) - 1),
                py.clamp(top, top + i64::from(bounds.size.height) - 1),
            ))
        })
        .min_by_key(|&(cx, cy)| (px.abs_diff(cx), py.abs_diff(cy)))
        .map_or((x, y), |(cx, cy)| (cx as f64, cy as f64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use libwayshot::region::{Position, Region, Size};

    fn output(x: i32, y: i32, width: u32, height: u32) -> LogicalRegion {
        LogicalRegion {
            inner: Region {
                position: Position { x, y },
                size: Size { width, height },
            },
        }
    }

    #[test]
    fn staggered_outputs_keep_the_pointer_on_the_requested_side() {
        let outputs = [output(0, 416, 1536, 864), output(1536, 0, 2048, 1280)];
        for (x, y, expected_y) in [
            (451., 229., 416.),
            (1535., 0., 416.),
            (1536., 0., 0.),
            (451., 417., 417.),
            (451., 1280., 1279.),
        ] {
            assert_eq!(visible_position(&outputs, x, y), (x, expected_y));
        }
    }

    #[test]
    fn stacked_outputs_use_the_closest_visible_row() {
        let outputs = [output(0, 0, 100, 100), output(0, 120, 100, 100)];
        assert_eq!(visible_position(&outputs, 50., 101.), (50., 99.));
        assert_eq!(visible_position(&outputs, 50., 117.), (50., 120.));
        assert_eq!(visible_position(&[], 23.5, 18.), (23.5, 18.));
    }
}
