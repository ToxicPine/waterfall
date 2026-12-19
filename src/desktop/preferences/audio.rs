use super::*;
impl Preferences {
    pub(super) fn audio(&self, cfg: &ConfigFile) {
        let page = self.page("audio", tr("Audio"), "audio-input-microphone-symbolic");
        let g = group(
            &page,
            tr("Session Audio"),
            tr("Reconnect to use a microphone if you started without one."),
        );
        self.switch(
            &g,
            tr("Microphone on Connect"),
            cfg.mic
                .unwrap_or_else(crate::options::default_mic_available),
            |c, v| c.mic = Some(v),
        );
        self.switch(
            &g,
            tr("Share System Audio"),
            cfg.system_audio.unwrap_or(false),
            |c, v| c.system_audio = Some(v),
        );
        self.switch(
            &g,
            tr("Play Agent Audio"),
            cfg.play_audio.unwrap_or(false),
            |c, v| c.play_audio = Some(v),
        );
        let wake = cfg.resolved_wake_config();
        self.switch(&g, tr("Play Chimes"), wake.chimes, |c, v| {
            c.wake_word.chimes = Some(v);
        });
        page.add(&self.devices);

        let missing = crate::environment::get().wake_model.is_err();
        let g = group(
            &page,
            tr("Wake Words"),
            if missing {
                tr("A wake model is required. Run Diagnostics to see which files are missing.")
            } else {
                tr(
                    "Local listening uses the microphone in standby even when session audio is muted. Separate phrases with commas.",
                )
            },
        );
        if missing && !wake.enabled {
            g.add(
                &adw::SwitchRow::builder()
                    .title(tr("Listen Locally"))
                    .sensitive(false)
                    .build(),
            );
            return;
        }
        self.switch(&g, tr("Listen Locally"), wake.enabled, |c, v| {
            c.wake_word.enabled = Some(v);
        });

        for (start, title, phrases) in [
            (true, tr("Start Phrases"), wake.start_phrases),
            (false, tr("Stop Phrases"), wake.stop_phrases),
        ] {
            self.field(&g, title, &phrases.join(", "), move |c, s| {
                let values = s.split(',').filter_map(optional).collect();
                if start {
                    c.wake_word.start_phrases = Some(values);
                } else {
                    c.wake_word.stop_phrases = Some(values);
                }
                Ok(())
            });
        }
        self.field(
            &g,
            tr("Detection Threshold"),
            &wake.threshold.to_string(),
            |c, s| {
                c.wake_word.threshold = Some(s.parse()?);
                Ok(())
            },
        );
    }
    pub(super) fn show_devices(&mut self, devices: crate::audio::AudioDeviceList) {
        self.devices.set_description(
            devices
                .warning
                .as_ref()
                .map(|_| tr("Some audio devices could not be listed. See Activity for details.")),
        );
        if let Some(message) = devices.warning {
            self.record(&message);
        }
        for row in self.device_rows.drain(..) {
            self.devices.remove(&row);
        }
        let cfg = self.opts.loaded_config.clone();
        for (input, title, devices, saved) in [
            (true, tr("Microphone"), devices.inputs, cfg.mic_device),
            (false, tr("Speaker"), devices.outputs, cfg.speaker_device),
        ] {
            let mut names = vec![tr("System Default").to_owned()];
            let mut ids = vec![None];
            for d in devices {
                names.push(d.label);
                ids.push(Some(d.id));
            }
            if !ids.contains(&saved)
                && let Some(id) = &saved
            {
                names.push(tr("{id} (unavailable)").replace("{id}", id));
                ids.push(saved.clone());
            }
            let index = ids.iter().position(|v| *v == saved).unwrap_or(0);
            let row = self.choice(
                &self.devices,
                title,
                &names.iter().map(String::as_str).collect::<Vec<_>>(),
                index,
                move |c, i| {
                    if input {
                        c.mic_device = ids[i].clone()
                    } else {
                        c.speaker_device = ids[i].clone()
                    }
                },
            );
            self.device_rows.push(row);
        }
    }
}
