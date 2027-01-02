use super::*;

impl Engine {
    // Only a verified overrun supplies raw axes. A plain Resynchronized
    // event after a lease change must still go through the release barrier.
    pub(super) fn restore_xbox(
        &mut self,
        id: u64,
        batch: &mut crate::worker::Batch,
        mut raw: [i32; 6],
    ) -> bool {
        let Some([xbox, keyboard]) = self.mapped.sources else {
            return false;
        };
        if id != xbox
            || self.directions_in_flight()
            || !self.mapped_input(id)
            || !self.private_route.forwarding()
            || !self.wants_private_gamepad()
            || !self.owns_pad()
            || self.mapped.resume_after.is_some()
            || self.private_fn_held()
            || self.home.is_some()
            || !self.devices.get(&keyboard).is_some_and(|peer| {
                peer.keyboard && peer.held.is_empty() && peer.quick_press.is_none()
            })
        {
            return false;
        }
        let mut snapshot = None;
        for event in batch.iter() {
            match event {
                Ok(PhysicalEvent::Resynchronized { device, held, axes })
                    if *device == id && snapshot.is_none() =>
                {
                    snapshot = Some((held, *axes));
                }
                Ok(PhysicalEvent::NativeControl { device, .. }) if *device == id => (),
                Ok(PhysicalEvent::LocalActivity { .. }) => (),
                // A complete keyboard tap can end with all keys up. No
                // recovered level proves on which side of that tap it began.
                _ => return false,
            }
        }
        let Some((held, axes)) = snapshot else {
            return false;
        };
        let device = &self.devices[&id];
        if device.keyboard
            || !device.blocked.is_empty()
            || device.stick_center.iter().any(Option::is_some)
            || device.trigger_center.contains(&true)
            || self
                .modifier()
                .is_some_and(|button| device.available.contains(button))
            || held
                .iter()
                .any(|b| b.reserved() || !device.available.contains(*b))
            || device.held.takes_over(false)
            || !self.level_mapping(id, device)
        {
            return false;
        }

        let mut next: Buttons = held.iter().copied().collect();
        let device = self.devices.get_mut(&id).expect("verified Xbox source");
        let previous = device.held;
        for &axis in Axis::ALL {
            let i = axis.index();
            if !axis.trigger() && device.raw_axes[i] == 0 && device.axes[i] == axes[i] {
                // Do not replay unchanged drift suppressed at acquisition.
                raw[i] = 0;
            }
        }
        device.axes = axes;
        device.raw_axes = raw;
        for (index, axis) in [Axis::LeftTrigger, Axis::RightTrigger]
            .into_iter()
            .enumerate()
        {
            if device.analog_triggers[index] {
                let button = trigger_button(axis);
                if sample_trigger(
                    device,
                    axis,
                    self.preset.mode,
                    axes[axis.index()],
                    self.preset.triggers,
                    previous.contains(button),
                ) {
                    next.insert(button);
                }
            }
        }
        device.held = next;
        self.release(|source| matches!(source, Source::Pad(source_id, button) if source_id == id && !next.contains(button)));
        for &button in Button::ALL {
            if next.contains(button) && !previous.contains(button) {
                if let BindingAction::Hold(OutputButton::Gamepad(target)) =
                    self.mapped.button(button, false)
                {
                    if !matches!(target.xbox_target(), Some(XboxTarget::Trigger(_))) {
                        self.hold(
                            Source::Pad(id, button),
                            Destination::Output(OutputButton::Gamepad(target)),
                        );
                    }
                }
            }
        }
        self.mapped_axes();
        batch.retain(|event| !matches!(event, Ok(PhysicalEvent::Resynchronized { device, .. }) if *device == id));
        true
    }

    // Thresholds, direction hysteresis, macros and adjusted curves can
    // depend on lost history. Only reconstitute a one-to-one level map.
    fn level_mapping(&self, id: u64, device: &Device) -> bool {
        if self.holds.iter().any(|hold| {
            hold.source.belongs(id)
                && !matches!(
                    hold.destination,
                    Destination::Output(OutputButton::Gamepad(_))
                )
        }) {
            return false;
        }
        for &side in StickSide::ALL {
            if self.preset.stick_for_layer(side.index(), false).mode != StickMode::Gamepad
                || self.preset.xbox_stick_for_layer(side, false).adjusted
            {
                return false;
            }
        }
        let mut used = Buttons::default();
        for &source in Button::ALL {
            if source.reserved() || !device.available.contains(source) {
                continue;
            }
            let analog = match source {
                Button::LeftTrigger => device.analog_triggers[0],
                Button::RightTrigger => device.analog_triggers[1],
                _ => false,
            };
            let target = match self.mapped.button(source, false) {
                BindingAction::Disabled => None,
                BindingAction::Hold(OutputButton::Gamepad(target))
                    if used.insert(target)
                        && analog
                            == matches!(target.xbox_target(), Some(XboxTarget::Trigger(_))) =>
                {
                    Some(target)
                }
                _ => return false,
            };
            // A key first pressed on an old Fn layer may still own a
            // different output after the modifier itself was released.
            if device.held.contains(source) && !analog {
                let expected =
                    target.map(|button| Destination::Output(OutputButton::Gamepad(button)));
                let current = self
                    .holds
                    .iter()
                    .find(|h| h.source == Source::Pad(id, source));
                if current.map(|h| h.destination) != expected {
                    return false;
                }
            }
        }
        true
    }
}
