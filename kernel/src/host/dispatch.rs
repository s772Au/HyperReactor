use super::*;

impl Host {
    /// Hand a model round the capture blocks pre-roll prepared for it.
    ///
    /// Pre-roll keys a block by trigger, configuration version, deadline and
    /// feed, and hands it out once. The round's own store is what its assembly
    /// reads; the host-wide store stays what a caller stages by hand. A block
    /// of another Trigger, another version or another deadline never reaches
    /// the round.
    /// Hand a model round the capture blocks prepared for it, or sample the
    /// shared timeline for feeds that have no prepared block: every
    /// non-preroll window and every event-driven round without a deadline.
    ///
    /// Pre-roll keys a block by trigger, configuration version, deadline and
    /// feed, and hands it out once. A round with a timer deadline takes that
    /// block when it exists; otherwise the feed is sampled at its anchor (the
    /// deadline, or the firing instant for an event round) from the shared
    /// timeline. A block of another Trigger, another version or another
    /// deadline never reaches the round.
    /// Rewrite this round's own recipe copy: configured capture feeds are
    /// replaced by the ephemeral view feed. The slot's bound recipe and every
    /// other round keep theirs.
    pub(super) fn install_view_recipe(&mut self, id: RoundId) {
        let Some(view) = self.rounds.get(id).and_then(|state| state.view.clone()) else {
            return;
        };
        let pre_roll_us = view
            .spec
            .feed
            .window
            .preroll_ms
            .unwrap_or(0)
            .saturating_mul(1_000);
        if let Some(turn) = self.rounds.get_mut(id).and_then(|state| state.turn.as_mut())
            && let Some(recipe) = turn.recipe.as_mut()
        {
            Arc::make_mut(recipe).replace_capture_feeds_with_view(pre_roll_us);
        }
    }

    pub(super) fn deliver_prepared(&mut self, id: RoundId, now: u64) {        let Some(state) = self.rounds.get(id) else {
            return;
        };
        let deadline = state.deadline_us;
        // The instant the Trigger event belongs to: the scheduled deadline for
        // a timer round, the firing instant otherwise. `sample_at=event` and
        // `sample_at=history` anchor their sampling here instead of at the
        // moment the request is assembled.
        let event_us = deadline.unwrap_or(state.fired_us);
        let Some(config) = state.config.clone() else {
            return;
        };
        let (source, version) = (state.source, state.version);
        // A view armed by an earlier round belongs to exactly this Trigger and
        // this configuration version. Taking it is the only way a round gets a
        // view; while one is attached the configured capture feeds are not
        // prepared or delivered at all, so there is no silent old-recipe image.
        let view = self.take_view_for_round(source, version.get(), id, now);
        if let Some(state) = self.rounds.get_mut(id) {
            state.view = view.clone();
        }
        let feeds: Vec<crate::contract::config::FeedSpec> = match &view {
            Some(view) => vec![view.spec.feed.clone()],
            None => config.capture.feeds.clone(),
        };
        let view_active = view.is_some();
        let source_label = self.trigger_label(source);
        let viewport = self.scene.viewport_roi();
        let mut preroll = std::mem::take(&mut self.preroll);
        let mut delivered = assembly::PreparedInputs::new();
        let mut reports = Vec::new();
        for feed in &feeds {
            // `input.blocks[*].sample_at` of the enabled image/video block that
            // refers to this capture feed decides when this feed is sampled.
            // A conflicting second value on the same feed is refused by
            // `contract::validate` at configuration time.
            let sample_at = feed_sample_at(&config, feed.id);
            // What `now` the sampler sees: `event` pins it to the event
            // instant, so even a `latest` window cannot pick a frame newer
            // than the event. `latest` and `history` read up to the assembly
            // instant.
            let sample_now = if sample_at == SampleAt::Event { event_us } else { now };
            let block = if sample_at == SampleAt::Reference {
                // A reference is an explicitly supplied resource: only a
                // trusted staged block (RoundInputs) can fill it. Never fall
                // back to sampling a fresh window behind the caller's back.
                None
            } else if let Some(deadline) = deadline {
                let request = preroll::BlockRequest {
                    trigger: source,
                    version: version.get(),
                    deadline_us: deadline,
                    feed_id: feed.id.to_string(),
                    geometry: preroll::feed_geometry(feed).or(viewport),
                    // A block whose frames carry no device-reported geometry is
                    // not handed to a round that expects a region.
                    allow_unknown_geometry: false,
                };
                match preroll.take(self.harness.kernel(), &request, now, &self.bus) {
                    Some(block) => Some(block),
                    // A timed pre-roll window keeps its own contract: without
                    // its prepared block the round degrades and names the
                    // missing feed instead of preparing a new image at fire
                    // time. Other windows (latest/at_ms/range_ms) sample the
                    // shared timeline at the deadline.
                    None if matches!(
                        &feed.window,
                        crate::contract::config::FeedWindow {
                            preroll_ms: Some(_),
                            fps: Some(_),
                            ..
                        }
                    ) =>
                    {
                        None
                    }
                    // `latest` samples as of the request (`now`): its window is
                    // moved forward to the assembly instant. `event` and
                    // `history` stay anchored at the event instant.
                    None => {
                        let (anchor, live_now) = if sample_at == SampleAt::Latest {
                            (now, now)
                        } else {
                            (event_us, sample_now)
                        };
                        preroll.deliver_live(self, source, version.get(), feed, anchor, live_now)
                    }
                }
            } else {
                // An event, condition, signal or program-driven round has no
                // predictable deadline: its anchor is the firing instant.
                // A Grace round of a timed Trigger is not an event round and
                // keeps the old contract: a pre-roll window without a new
                // deadline gets no freshly encoded image on the host thread.
                let event_driven = !matches!(
                    config.source.kind,
                    crate::contract::config::SourceKind::Once
                        | crate::contract::config::SourceKind::Periodic
                );
                let preroll_window = matches!(
                    &feed.window,
                    crate::contract::config::FeedWindow {
                        preroll_ms: Some(_),
                        fps: Some(_),
                        ..
                    }
                );
                if preroll_window && !event_driven {
                    None
                } else if matches!(sample_at, SampleAt::Event | SampleAt::History) {
                    // `event`: the snapshot as of the event instant, multi-frame
                    // history windows included. `history`: the configured
                    // historical window, anchored at the event instant.
                    preroll.deliver_live(self, source, version.get(), feed, event_us, sample_now)
                } else {
                    preroll.deliver_live(self, source, version.get(), feed, now, now)
                }
            };
            let anchor = deadline.unwrap_or(now);
            let Some(block) = block else {
                // A test/bench staging block can still fill this feed in
                // RoundInputs; account for it as staged instead of claiming a
                // missing frame that the request actually carries.
                if let Some(staged) = self.staged_for_round(source, version.get()).get(assembly::capture_feed_key(feed.id))
                    && staged.generation == self.scene().generation
                    && let assembly::PreparedSample::Images(images) = &staged.sample
                    && !images.is_empty()
                    && assembly::staged_capture_valid(feed, images, now, self.scene().dpr())
                {
                    let newest = images.iter().map(|image| image.captured_us).max();
                    let oldest = images.iter().map(|image| image.captured_us).min();
                    reports.push(round::MediaFeedReport {
                        feed: feed.id,
                        window: feed_window_name(feed),
                        planned: images.len(),
                        filled: images.len(),
                        unique: images.len(),
                        complete: false,
                        duplicates: 0,
                        missing: 0,
                        truncated: false,
                        anchor_us: anchor,
                        now_us: now,
                        frame_ids: Vec::new(),
                        frame_times_us: Vec::new(),
                        frame_offsets_us: Vec::new(),
                        newest_age_us: newest.map(|at| now.saturating_sub(at)),
                        oldest_age_us: oldest.map(|at| now.saturating_sub(at)),
                        ready_hits: 0,
                        post_trigger_encodes: 0,
                        skipped_formats: Vec::new(),
                        staged: true,
                    });
                    continue;
                }
                let planned = planned_positions(feed);
                reports.push(round::MediaFeedReport {
                    feed: feed.id,
                    window: feed_window_name(feed),
                    planned,
                    filled: 0,
                    unique: 0,
                    complete: false,
                    duplicates: 0,
                    missing: planned,
                    truncated: false,
                    anchor_us: anchor,
                    now_us: now,
                    frame_ids: Vec::new(),
                    frame_times_us: Vec::new(),
                    frame_offsets_us: Vec::new(),
                    newest_age_us: None,
                    oldest_age_us: None,
                    ready_hits: 0,
                    post_trigger_encodes: 0,
                    skipped_formats: Vec::new(),
                    staged: false,
                });
                continue;
            };
            let captured = block
                .frames
                .last()
                .and_then(|wanted| {
                    preroll
                        .timeline()
                        .frames()
                        .find(|frame| frame.id == *wanted)
                })
                .map_or(block.prepared_us, |frame| frame.captured_us);
            // What the device reported about the block's first frame: the
            // ready key takes its geometry from there.
            let report = block
                .frames
                .first()
                .and_then(|wanted| preroll.frame_geometry(*wanted))
                .copied();
            let mut ready_hits = 0usize;
            let mut post_trigger_encodes = 0usize;
            let frame_offsets_us: Vec<i64> = block
                .frame_times_us
                .iter()
                .map(|at| *at as i64 - anchor as i64)
                .collect();
            // The provenance note travels directly behind each view image in
            // the next actual request: mode, encoding, window, source Trigger,
            // round, anchor and the captured frame times. It also states that
            // the observation is ephemeral.
            let view_note = view.as_ref().map(|view| {
                format!(
                    "view observation; ephemeral=true; mode={}; format={}; window={}; source={}; round={}; version={}; anchor_us={}; captured_us={}; frame_times_us={:?}; frame_offsets_us={:?}; planned={}; filled={}; complete={}; feed={}",
                    view.spec.mode.name(),
                    view.spec.format(),
                    view.spec.window_label(),
                    source_label,
                    id.get(),
                    view.version,
                    anchor,
                    captured,
                    block.frame_times_us,
                    frame_offsets_us,
                    block.planned,
                    block.filled,
                    block.complete,
                    crate::prompt::VIEW_FEED_ID,
                )
            });
            let images: Vec<assembly::PreparedImage> = block
                .images
                .iter()
                .enumerate()
                .filter_map(|(index, image)| {
                    // The encoder pool already made the JPEG and the Base64
                    // of a block that was ready in time: take the URL from the
                    // store and never encode on the host thread. The format of
                    // an image is the one it was actually encoded with: a
                    // skipped format leaves no hole in the order.
                    let format = block.image_formats.get(index)?;
                    // The ready key and the fallback host encode both use the
                    // quality the block was actually planned and encoded with:
                    // its declared capture feed quality (from the snapshot).
                    let ready = report.as_ref().and_then(|report| {
                        let key = preroll::key_of(&block, report, format, block.quality)?;
                        preroll.ready_get(&key, source)
                    });
                    let url = match ready {
                        Some(ready) => {
                            ready_hits += 1;
                            ready.payload().field().map(str::to_owned)
                        }
                        None => {
                            post_trigger_encodes += 1;
                            self.image_url_calls.fetch_add(1, Ordering::Relaxed);
                            image_url(image, block.quality)
                        }
                    };
                    url.map(|url| {
                        let mut annotations = image.annotations.clone();
                        if let Some(label) = &view_note {
                            annotations.push(crate::media::frame::Annotation {
                                kind: "view".to_owned(),
                                bbox: None,
                                clickable: false,
                                label: label.clone(),
                            });
                        }
                        assembly::PreparedImage {
                        url,
                        width: image.width,
                        height: image.height,
                        pinned: view_active,
                        captured_us: captured,
                        annotations,
                    }
                    })
                })
                .collect();
            let window = feed_window_name(feed);
            if images.is_empty() {
                // The pool produced no image this build can put in a request.
                self.bus.emit(
                    now,
                    EventKind::FrameMissing,
                    Some(source),
                    Some(id.get()),
                    json!({
                        "feed": feed.id,
                        "count": block.frames.len(),
                        "reason": "the prepared block could not be encoded for a request",
                    }),
                );
                reports.push(round::MediaFeedReport {
                    feed: feed.id,
                    window,
                    planned: block.planned,
                    filled: block.filled,
                    unique: block.frames.len(),
                    complete: false,
                    duplicates: block.duplicates,
                    missing: block.missing.len(),
                    truncated: block.truncated,
                    anchor_us: anchor,
                    now_us: now,
                    frame_ids: block.frames.clone(),
                    frame_times_us: block.frame_times_us.clone(),
                    frame_offsets_us,
                    newest_age_us: block.frame_times_us.last().map(|at| now.saturating_sub(*at)),
                    oldest_age_us: block.frame_times_us.first().map(|at| now.saturating_sub(*at)),
                    ready_hits,
                    post_trigger_encodes,
                    skipped_formats: block.skipped_formats.clone(),
                    staged: false,
                });
                continue;
            }
            if !block.missing.is_empty() || block.truncated {
                self.bus.emit(
                    now,
                    EventKind::FrameMissing,
                    Some(source),
                    Some(id.get()),
                    json!({
                        "feed": feed.id,
                        "count": block.missing.len(),
                        "truncated": block.truncated,
                        "reason": "the prepared block is short of the requested window",
                    }),
                );
            }
            reports.push(round::MediaFeedReport {
                feed: feed.id,
                window,
                planned: block.planned,
                filled: block.filled,
                unique: block.frames.len(),
                complete: block.complete,
                duplicates: block.duplicates,
                missing: block.missing.len(),
                truncated: block.truncated,
                anchor_us: anchor,
                now_us: now,
                frame_ids: block.frames.clone(),
                frame_times_us: block.frame_times_us.clone(),
                frame_offsets_us,
                newest_age_us: block.frame_times_us.last().map(|at| now.saturating_sub(*at)),
                oldest_age_us: block.frame_times_us.first().map(|at| now.saturating_sub(*at)),
                ready_hits,
                post_trigger_encodes,
                skipped_formats: block.skipped_formats.clone(),
                staged: false,
            });
            delivered.install(assembly::PreparedBlock {
                feed: assembly::capture_feed_key(feed.id),
                sample: assembly::PreparedSample::Images(images),
                prepared_us: block.prepared_us,
                generation: block.scene_generation,
            });
        }
        self.preroll = preroll;
        if let Some(state) = self.rounds.get_mut(id) {
            state.prepared = delivered;
            state.media = reports;
        }
    }

    /// Route one turn the scheduler emitted. Returns the round.
    ///
    /// `deadline` is the timer instant a scheduler pass emitted the turn for,
    /// when it was one; a round an event or a call started has none. A model
    /// round with a deadline receives the capture blocks pre-roll prepared
    /// for exactly that trigger, version, deadline and feed.
    /// Refresh macro symbols, then synchronize the recipe snapshot of the
    /// round that is about to assemble its model request. This runs at the
    /// start of a fresh round and on a deferred archive round's retry (both
    /// have not opened a model stream yet); it copies the live core-tool allow
    /// list as well as the symbol macro offers. A turn already in flight keeps
    /// its own recipe snapshot and never passes through here again.
    pub(super) fn refresh_round_symbols(&mut self, id: RoundId, now: u64) {
        macro_host::refresh_all(self, now);
        // Dynamic P04 schema: enabled host-published algorithms visible to the
        // caller Trigger (VIEW|HID|RUN) for this round. Computed before the
        // mutable split of self; in-flight rounds keep their own recipe copy.
        let source = self.rounds.get(id).and_then(|state| state.turn.as_ref()).map(|turn| turn.source());
        let algorithm_names = source.map(|source| Arc::new(self.tracking_visible_names_for(source)));
        let Self {
            rounds, harness, ..
        } = self;
        if let Some(turn) = rounds.get_mut(id).and_then(|state| state.turn.as_mut()) {
            harness.kernel().refresh_turn_symbol_macro_offers(turn);
            harness.kernel().refresh_turn_core_allowed(turn);
            harness.kernel().refresh_turn_track_algorithms(turn, algorithm_names);
        }
    }

    /// Map the kernel's additive tick-ledger observations to the event bus.
    pub(super) fn drain_tick_events(&mut self) {
        for tick in self.harness.kernel_mut().take_tick_events() {
            let data = tick.to_json();
            self.bus.emit(
                tick.at_us,
                EventKind::Other("trigger.tick".to_owned()),
                Some(tick.trigger),
                None,
                data,
            );
        }
    }

    /// Map broadcast-event merge/drop receipts to trigger.event on the bus.
    pub(super) fn drain_event_notices(&mut self) {
        for notice in self.harness.kernel_mut().take_event_notices() {
            let at = notice.at_us;
            let trigger = notice.trigger;
            let data = notice.to_json();
            self.bus.emit(
                at,
                EventKind::Other("trigger.event".to_owned()),
                Some(trigger),
                None,
                data,
            );
        }
    }

    pub(crate) fn dispatch_turn(&mut self, turn: Turn, deadline: Option<u64>, now: u64) -> RoundId {
        self.dispatch_with_text(turn, deadline, now, None)
    }

    pub(super) fn dispatch_with_text(
        &mut self,
        mut turn: Turn,
        deadline: Option<u64>,
        now: u64,
        text_reply: Option<model_text::Sender>,
    ) -> RoundId {
        turn.wake_on_reply(&self.stop.inner);
        if self.stop_checkpoint(now) || self.is_estopped() {
            // The public dispatch API and nested calls require an id for
            // this already-issued turn, even when no executor can start.
            let id = self.begin_round(turn, now);
            self.fail_round(id, "estopped before dispatch", now);
            return id;
        }
        macro_host::refresh_all(self, now);
        let source = turn.source();
        let target = turn.target();
        let opportunity_us = turn.opportunity_us();
        let fired_tick = !turn.is_grace()
            && turn
                .config()
                .is_some_and(|config| config.source.kind == crate::contract::config::SourceKind::Periodic);
        // A tool Trigger is reachable only through a call. A signal carries no
        // reply channel — T03e gives a signal its payload and its sender, so
        // the sender alone no longer tells a signal from a call — and the round
        // is refused before it can occupy the tool's queue.
        if !turn.expects_reply() && self.tools.handles.values().any(|h| *h == source) {
            let id = self.begin_round(turn, now);
            self.fail_round(id, "a tool is reachable only through a call", now);
            return id;
        }
        let next_due = self.harness.kernel().next_due_us(source);
        self.bus.emit(
            now,
            EventKind::TriggerFired,
            Some(source),
            None,
            json!({"next_due_us": next_due}),
        );
        let id = self.begin_round(turn, now);
        if fired_tick {
            self.bus.emit(
                now,
                EventKind::Other("trigger.tick".to_owned()),
                Some(source),
                Some(id.get()),
                json!({
                    "opportunity_us": opportunity_us,
                    "due_us": opportunity_us,
                    "outcome": "fired",
                    "reason": null,
                    "merged_into": null,
                    "admission_wait_us": now.saturating_sub(opportunity_us),
                }),
            );
        }
        if let Some(voice) = self.pending_voice_payload.take()
            && let Some(state) = self.rounds.get_mut(id)
        {
            state.voice_payload = Some(voice);
        }
        if let Some(state) = self.rounds.get_mut(id) {
            state.deadline_us = deadline;
            state.text_reply = text_reply.map(model_text::Pending::new);
        }
        // TriggerFired/RoundStarted observers may request stop. The turn
        // and receipt now belong to the round, so estop will settle both.
        if self.stop_checkpoint(now) || self.is_estopped() {
            return id;
        }
        if matches!(target, Target::Llm) {
            #[cfg(feature = "sqlite")]
            self.ensure_archive_grants();
            self.deliver_prepared(id, now);
        }
        match target {
            Target::Llm => {
                self.model_rounds += 1;
                llm::start(self, id, now);
            }
            // A Kernel Program round goes through the same lane as any other
            // program: the kernel only accepts `invoke_kernel` on a turn the
            // lane has released.
            Target::Kernel(_) | Target::Program(_) | Target::Function(_) => {
                self.enqueue_program_round(id, now)
            }
            Target::Macro { id: macro_id, version } => {
                macro_host::start_direct(self, id, macro_id, version, now);
            }
        }
        id
    }

    /// Route a turn the kernel issued to a caller of this host and drive one
    /// step. Used by a host that produces turns outside the scheduler, for
    /// example the child of a `signals::call`.
    pub fn dispatch(&mut self, turn: Turn, now: u64) -> RoundId {
        self.now = now;
        #[cfg(feature = "sqlite")]
        self.sync_archive_acl();
        macro_host::refresh_all(self, now);
        let id = self.dispatch_turn(turn, None, now);
        self.drive(now);
        id
    }

    /// End a round whose turn the host no longer owns: the kernel already
    /// failed it (a dropped lane entry) or a runner holds it.
    pub fn abort_round_without_turn(&mut self, id: RoundId, reason: &str, now: u64) {
        let Some(existing) = self.rounds.get(id) else {
            return;
        };
        let mut data = json!({"reason": reason});
        existing.attach_audit_effect_ledger(&mut data);
        existing.attach_attribution(&mut data);
        let Some(round) = self.rounds.remove(id) else { return; };
        self.checkpoint_clear_dispatches_round(id, None);
        self.bus.emit(
            now,
            EventKind::RoundAborted,
            Some(round.source),
            Some(id.get()),
            data,
        );
    }

    pub(super) fn enqueue_program_round(&mut self, id: RoundId, now: u64) {
        let Some(turn) = self.rounds.take_turn(id) else {
            return;
        };
        let source = turn.source();
        let target = turn.target();
        let program = target.program_id().unwrap_or_default();
        let function = self
            .harness
            .kernel()
            .entry_name(target)
            .unwrap_or("")
            .to_owned();
        self.next_event += 1;
        let event = self.next_event;
        match self
            .harness
            .kernel_mut()
            .enqueue_program(Invocation { turn, event })
        {
            Ok(superseded) => {
                if let Some(old) = superseded {
                    self.cancel_queued(program, old, now);
                }
                if let Some(round) = self.rounds.get_mut(id) {
                    round.phase = Phase::Preparing;
                }
                if self.rounds.get(id).is_some_and(|round| round.exclusive) {
                    self.exclusive_pending.push(id);
                }
                self.queued.push((program, id, event, function.clone()));
                self.bus.emit(
                    now,
                    EventKind::ProgramEnqueued,
                    Some(source),
                    Some(id.get()),
                    json!({"program": program, "function": function}),
                );
            }
            Err(invocation) => {
                // The lane is full: the host retries after a backoff or fails
                // explicitly.
                let at = self.retry_at(now, 0);
                self.retry.push((invocation, id, 0, at));
                self.bus.emit(
                    now,
                    EventKind::ProgramEnqueued,
                    Some(source),
                    Some(id.get()),
                    json!({"program": program, "function": function, "queued": false, "reason": "the lane is full"}),
                );
            }
        }
    }

    /// The round a runner dequeued, by the event reference of its invocation.
    pub(crate) fn take_queued(&mut self, program: u64, event: u64) -> Option<RoundId> {
        let index = self
            .queued
            .iter()
            .position(|(p, _, e, _)| *p == program && *e == event)?;
        Some(self.queued.remove(index).1)
    }

    /// A full program lane returned this invocation for a later retry.
    /// Runners must leave both the turn and its round with the host.
    pub fn awaiting_lane_retry(&self, round: RoundId) -> bool {
        self.retry.iter().any(|(_, id, _, _)| *id == round)
    }

    /// The host-owned event reference of a round whose invocation is still in
    /// the host queue. A runner that adopts the round before the kernel lane
    /// releases it uses this to match the released invocation to its round
    /// exactly, instead of assuming the round order equals the dequeue order.
    pub fn queued_event(&self, round: RoundId) -> Option<u64> {
        self.queued
            .iter()
            .find(|(_, id, _, _)| *id == round)
            .map(|(_, _, event, _)| *event)
    }

    /// Forget the queue entry of a round another runner adopted. That runner
    /// owns the round from then on: the host no longer counts it as queued,
    /// and an emergency stop does not announce a cancellation for it.
    pub fn forget_queued_round(&mut self, round: RoundId) -> bool {
        let before = self.queued.len();
        self.queued.retain(|(_, id, _, _)| *id != round);
        self.queued.len() != before
    }

    /// Forget the exclusive-pending entry of a round another runner adopted.
    /// The runner binds the exclusive instance itself.
    pub fn forget_exclusive_pending(&mut self, round: RoundId) -> bool {
        let before = self.exclusive_pending.len();
        self.exclusive_pending.retain(|id| *id != round);
        self.exclusive_pending.len() != before
    }

    /// A queued invocation the kernel dropped: its round ends without a turn
    /// of its own, because the kernel already failed it.
    pub(crate) fn cancel_queued(&mut self, program: u64, event: u64, now: u64) {
        let Some(index) = self
            .queued
            .iter()
            .position(|(p, _, e, _)| *p == program && *e == event)
        else {
            return;
        };
        let (_, round, _, function) = self.queued.remove(index);
        let latest = self.rounds.get(round).and_then(|r| r.config.as_ref())
            .is_some_and(|c| c.target.policy == crate::contract::config::Policy::Latest);
        self.bus.emit(
            now,
            EventKind::ProgramCancelled,
            None,
            Some(round.get()),
            json!({"program": program, "function": function, "event": event, "reason": "dropped from the lane"}),
        );
        self.forget_exclusive_pending(round);
        if latest {
            self.abort_round_without_turn(round, "dropped from the lane", now);
        } else {
            self.rounds.remove(round);
        }
    }

    /// The instant of the next attempt of a handed-back invocation. The
    /// interval is `programs.retry_us` and doubles with every attempt.
    pub(super) fn retry_at(&self, now: u64, attempts: u32) -> u64 {
        let base = self.config.programs.retry_us.max(1);
        let factor = 1u64 << attempts.min(16);
        now.saturating_add(base.saturating_mul(factor))
    }

    /// Retry the invocations a full lane refused once their interval has
    /// elapsed, or fail them explicitly.
    pub(super) fn retry_lanes(&mut self, now: u64) {
        if self.retry.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.retry);
        let mut again = Vec::new();
        for (invocation, round, attempts, at) in pending {
            if at > now {
                again.push((invocation, round, attempts, at));
                continue;
            }
            let target = invocation.turn.target();
            let program = target.program_id().unwrap_or_default();
            let function = self
                .harness
                .kernel()
                .entry_name(target)
                .unwrap_or("")
                .to_owned();
            let source = invocation.turn.source();
            let event = invocation.event;
            match self.harness.kernel_mut().enqueue_program(invocation) {
                Ok(superseded) => {
                    if let Some(old) = superseded {
                        self.cancel_queued(program, old, now);
                    }
                    self.queued.push((program, round, event, function.clone()));
                    self.bus.emit(
                        now,
                        EventKind::ProgramEnqueued,
                        Some(source),
                        Some(round.get()),
                        json!({"program": program, "function": function, "retried": attempts + 1}),
                    );
                }
                Err(invocation) if attempts + 1 < 8 => {
                    let next = self.retry_at(now, attempts + 1);
                    again.push((invocation, round, attempts + 1, next));
                }
                Err(invocation) => {
                    let turn = invocation.turn;
                    if let Some(state) = self.rounds.get_mut(round) {
                        state.turn = Some(turn);
                    }
                    self.fail_round(round, "the program lane stayed full", now);
                }
            }
        }
        self.retry = again;
    }

    /// A program with no runner never dispatches: its queued invocations are
    /// failed and their rounds aborted.
    pub(super) fn drain_unrouted_programs(&mut self, now: u64) {
        let routed: Vec<u64> = self
            .runners
            .iter()
            .flat_map(|runner| runner.programs())
            .collect();
        let mut keep = Vec::new();
        let mut unrouted = Vec::new();
        for entry in std::mem::take(&mut self.queued) {
            if routed.contains(&entry.0) {
                keep.push(entry);
            } else {
                unrouted.push(entry);
            }
        }
        self.queued = keep;
        for (program, round, event, function) in unrouted {
            let _ = self.harness.kernel_mut().drain_program(program, |_event| {});
            self.bus.emit(
                now,
                EventKind::ProgramCancelled,
                None,
                Some(round.get()),
                json!({"program": program, "function": function, "event": event, "reason": "no runner is installed"}),
            );
            self.rounds.remove(round);
        }
    }

    /// Turn the kernel's configuration events into observation events.
    pub(super) fn apply_queued_config(&mut self) {
        // Avoid a slot scan on the common no-edit path. The normal drive
        // still settles terminal statuses even when no edits were queued.
        if !self.harness.kernel().events.is_empty() {
            self.drain_config_events();
        }
    }

    // A Trigger registered as a program has no model recipe. Bind it on the
    // first effective switch, before admission snapshots the next turn. Read
    // the live config because a second edit may already have superseded it.
    pub(super) fn bind_first_model_after_program(&mut self, handle: Handle) {
        self.pending_model_bindings.remove(&handle.slot);
        let Some(slot) = self.kernel().lookup(handle) else {
            return;
        };
        let Some(config) = slot.config.as_ref() else {
            return;
        };
        if slot.recipe.is_some() || config.target.kind != TargetKind::Llm {
            return;
        }
        // Only a fresh base needs no source authority. Keep existing history
        // and archive ownership untouched, including any revoked grants.
        if slot.active == 0
            && config.context.anchor == "base"
            && self.check_symbol_offers(config, slot.rights).is_ok()
        {
            let protocol = assembly::protocol_of(config);
            let names = assembly::core_tool_names_for(self, slot.ring, protocol);
            if let Some(point) = assembly::prefix_for_names(config, &names) {
                let allowed = assembly::allowed_core_names(self, handle, slot.ring, protocol);
                if self
                    .kernel_mut()
                    .bind_config_prompt_with_core(handle, point, Arc::new(allowed))
                {
                    return;
                }
            }
        }
        // Retry only on a subsequent effective edit. Never poll or infer
        // eligibility from an empty recipe alone.
        self.pending_model_bindings.insert(handle.slot, handle);
    }

    pub(super) fn drain_config_events(&mut self) {
        let kernel_id = self.harness.kernel().id;
        let events: Vec<_> = self.harness.kernel_mut().drain_config_queue().collect();
        for crate::QueuedConfigEvent { event, parked } in events {
            let label = event
                .after
                .as_ref()
                .or(event.before.as_ref())
                .map(|c| c.identity.id.clone())
                .unwrap_or_default();
            let handle = handle_of_label(kernel_id, &label);
            let actor = match &event.by {
                crate::contract::Actor::Host => "host".to_owned(),
                crate::contract::Actor::System => "system".to_owned(),
                crate::contract::Actor::Trigger(id) => id.clone(),
            };
            let changes: Vec<serde_json::Value> = event
                .changes
                .iter()
                .map(|change| {
                    json!({
                        "path": change.path.to_string(),
                        "before": change.before,
                        "after": change.after,
                    })
                })
                .collect();
            // Replay each installation with its own timestamp and snapshot.
            // The current kernel config may already be several edits ahead.
            // A single replacement can change both lifecycle and budget.
            if !parked
                && matches!(
                    event.kind,
                    ConfigEventKind::Edited
                        | ConfigEventKind::Retargeted
                        | ConfigEventKind::Paused
                        | ConfigEventKind::Resumed
                )
                && let (Some(handle), Some(config)) = (handle, event.after.as_ref())
                && self.harness.kernel().config(handle).is_some()
            {
                let now = self.now.max(event.at_us);
                self.sync_effective_budget(handle, config, event.at_us, now);
                let switched = config.target.kind == TargetKind::Llm
                    && event
                        .before
                        .as_ref()
                        .is_some_and(|c| c.target.kind == TargetKind::Program);
                if switched || self.pending_model_bindings.get(&handle.slot) == Some(&handle) {
                    self.bind_first_model_after_program(handle);
                }
            }
            match event.kind {
                ConfigEventKind::Created => {
                    if let Some(handle) = handle {
                        self.pending_model_bindings.remove(&handle.slot);
                    }
                    let source = event
                        .after
                        .as_ref()
                        .map(|c| c.source.kind.as_str().to_owned())
                        .unwrap_or_default();
                    self.bus.emit(
                        event.at_us,
                        EventKind::TriggerCreated,
                        handle,
                        None,
                        json!({
                            "config_version": event.version.get(),
                            "source": source,
                            "group": event.after.as_ref().and_then(|c| c.identity.group.as_deref()),
                            "labels": event.after.as_ref().map(|c| &c.identity.labels),
                            "status": "running",
                        }),
                    );
                    // A Trigger created through `tg new`/`copy` carries its own
                    // effective configuration: bind its voice lane or raise.
                    // Use the Created snapshot itself: an edit queued behind it
                    // is applied by its own Edited event, not by this creation.
                    // Keep the creation event observable, but never bind a
                    // retired generation over the caller's immediate retry.
                    if let Some(handle) = handle
                        && let Some(live) = self.harness.kernel().config(handle)
                    {
                        let config = event.after.clone().unwrap_or_else(|| live.clone());
                        // Reincarnation publishes the new generation's Created
                        // event before the old generation's Deleted event. The
                        // old handle still recorded as voice/raise owner is
                        // the replaced generation of this same slot (it is no
                        // longer a live config in the kernel), so move its
                        // binding to the new generation before applying the
                        // new configuration. A live owner in another slot is
                        // never touched and still refuses the new binding.
                        let (stale_voice, stale_boost) = {
                            let kernel = self.harness.kernel();
                            let stale = |owner: Handle| {
                                owner != handle
                                    && owner.slot == handle.slot
                                    && kernel.config(owner).is_none()
                            };
                            (
                                kernel.voice_binding().filter(|owner| stale(*owner)),
                                kernel
                                    .active_burst()
                                    .map(|(owner, _, _)| owner)
                                    .filter(|owner| stale(*owner)),
                            )
                        };
                        if let Some(owner) = stale_voice {
                            self.harness.kernel_mut().unbind_voice(owner);
                        }
                        if let Some(owner) = stale_boost {
                            self.harness.kernel_mut().withdraw_burst(owner);
                        }
                        // A Created event for a handle this host did not already
                        // bind (tg new/copy/reincarnation) establishes its raise
                        // at the creation instant. `Host::register` already bound
                        // the same handle and recorded its budget; its later
                        // Created drain only reconciles against that record and
                        // must not move the deadline to the step clock.
                        if self.budget_applied.contains_key(&handle) {
                            let now = self.now.max(event.at_us);
                            self.sync_effective_budget(handle, &config, event.at_us, now);
                        } else {
                            let now = self.now.max(event.at_us);
                            self.apply_budget(handle, &config, event.at_us, now);
                        }
                    }
                }
                ConfigEventKind::Edited | ConfigEventKind::Retargeted => {
                    // Blocks prepared for another version of this Trigger are
                    // dropped: geometry and formats live in the version.
                    if let Some(handle) = handle {
                        self.preroll.ready_invalidate(
                            crate::media::ready::Invalidation::Version {
                                trigger: handle,
                                version: event.version.get(),
                            },
                        );
                    }
                    self.bus.emit(
                        event.at_us,
                        EventKind::TriggerConfigChanged,
                        handle,
                        None,
                        json!({"version": event.version.get(), "actor": actor, "changes": changes}),
                    );
                }
                kind => {
                    // Only a capability list is non-terminal. A fire-only
                    // stop uses "fire", a kernel termination has no note.
                    let partial = kind == ConfigEventKind::Revoked
                        && event.note.as_deref().is_some_and(|note| note != "fire");
                    let mut data = json!({"from": "", "to": kind.as_str(), "note": event.note});
                    if partial {
                        data["scope"] = json!("capabilities");
                        data["actor"] = json!(actor);
                    }
                    self.bus.emit(
                        event.at_us,
                        EventKind::TriggerStateChanged,
                        handle,
                        None,
                        data,
                    );
                    if matches!(
                        kind,
                        ConfigEventKind::Stopped
                            | ConfigEventKind::Deleted
                            | ConfigEventKind::Expired
                            | ConfigEventKind::Exhausted
                            | ConfigEventKind::Revoked
                    ) {
                        if let Some(handle) = handle {
                            self.preroll.ready_invalidate(
                                crate::media::ready::Invalidation::Revoked { reader: handle },
                            );
                        }
                        // Discard prepared reads even on partial withdrawal,
                        // but leave this live generation's bindings intact.
                        if partial {
                            continue;
                        }
                        if let Some(handle) = handle {
                            // A finished instance keeps no voice lane and no
                            // temporary raise: both belong to the live generation.
                            self.release_budget(handle);
                            if self.pending_model_bindings.get(&handle.slot) == Some(&handle) {
                                self.pending_model_bindings.remove(&handle.slot);
                            }
                        }
                        self.bus.emit(
                            event.at_us,
                            EventKind::TriggerFinished,
                            handle,
                            None,
                            json!({"status": kind.as_str(), "reason": actor}),
                        );
                        // A stopped/revoked producer's cached Program text is
                        // cleared; a later block sees an explicit stopped state,
                        // never the old bytes.
                        if let Some(handle) = handle {
                            for output in self.program_output.values_mut() {
                                if output.producer == handle {
                                    output.text.clear();
                                    output.truncated = false;
                                    output.state = ProgramTextState::Stopped;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
