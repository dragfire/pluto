use super::*;

fn observation(m: &Reference, history: Vec<String>, screen: Vec<String>) -> Observation {
    let last = m.volatile_texts().pop().unwrap();
    let row = screen.iter().rposition(|s| s == &last).unwrap_or(0);
    Observation {
        history,
        screen,
        cursor: (0, row as u16),
        ops: vec![],
    }
}

fn duplicate(o: &Observation) -> Observation {
    Observation {
        history: o.history.clone(),
        screen: o.screen.clone(),
        cursor: o.cursor,
        ops: o.ops.clone(),
    }
}

fn verdict(m: &Reference, o: &Observation, t: &Transition) -> Result<(), String> {
    check(m, o, t, &[], &o.screen).map(|_| ())
}

/// The verdict on a corruption, against the state it deviates from.
///
/// The matrices build a valid observation and then corrupt it, so the valid one is
/// the previous state — and passing an empty history instead left the append-only
/// rule with nothing to compare against. A row deleted from scrollback then looked
/// like a shorter history that the band's room could explain, which the matrix
/// itself reported once its fixtures stopped supplying their own allowance.
fn verdict_against(
    m: &Reference,
    o: &Observation,
    t: &Transition,
    previous: &Observation,
) -> Result<(), String> {
    check(m, o, t, &previous.history, &previous.screen).map(|_| ())
}

fn fixture(m: &Reference, shell_banked: usize, cement_banked: usize) -> Observation {
    let shell = if m.shell_alive {
        m.surviving_shell()
    } else {
        vec![]
    };
    let mut history: Vec<String> = shell[..shell_banked]
        .iter()
        .map(|s| s.to_string())
        .collect();
    history.extend(m.retained[..cement_banked].iter().map(|r| r.text.clone()));
    let mut screen: Vec<String> = shell[shell_banked..]
        .iter()
        .map(|s| s.to_string())
        .collect();
    screen.extend(m.retained[cement_banked..].iter().map(|r| r.text.clone()));
    screen.extend(m.volatile_texts());
    assert!(screen.len() <= m.size.height as usize);
    screen.resize(m.size.height as usize, String::new());
    observation(m, history, screen)
}

fn model(height: u16, kinds: &[Cement], overlay: usize) -> Reference {
    let mut m = Reference::new(height, 0);
    for kind in kinds {
        m.append(*kind);
    }
    // A hand-built state: the rows are on the terminal already.
    m.drawn();
    m.overlay = overlay;
    m
}

/// Every single-row corruption of an observation: delete, duplicate and reorder
/// each row of history and of the band, drop the live block, move the caret, and
/// issue a purge nothing authorized.
///
/// One generator, shared by the matrices, so a state added to one is corrupted the
/// same way as every other.
fn mutations(o: &Observation) -> Vec<(&'static str, Observation)> {
    let live = o.cursor.1 as usize;
    let mut mutations: Vec<(&str, Observation)> = vec![];
    for i in 0..o.history.len() {
        if !o.history[i].is_empty() {
            let mut bad = duplicate(o);
            bad.history.remove(i);
            mutations.push(("delete-history", bad));
            let mut bad = duplicate(o);
            bad.history.insert(i, o.history[i].clone());
            mutations.push(("duplicate-history", bad));
        }
        if i + 1 < o.history.len() && o.history[i] != o.history[i + 1] {
            let mut bad = duplicate(o);
            bad.history.swap(i, i + 1);
            mutations.push(("reorder-history", bad));
        }
    }
    for i in 0..live {
        if !o.screen[i].is_empty() {
            let mut bad = duplicate(o);
            bad.screen[i].clear();
            mutations.push(("delete-screen", bad));
            let mut bad = duplicate(o);
            bad.screen.insert(i, o.screen[i].clone());
            bad.screen.pop();
            bad.cursor.1 += 1;
            mutations.push(("duplicate-screen", bad));
        }
        if i + 1 < live
            && !o.screen[i].is_empty()
            && !o.screen[i + 1].is_empty()
            && o.screen[i] != o.screen[i + 1]
        {
            let mut bad = duplicate(o);
            bad.screen.swap(i, i + 1);
            mutations.push(("reorder-screen", bad));
        }
    }
    let mut bad = duplicate(o);
    bad.screen[live].clear();
    mutations.push(("delete-live", bad));
    let mut bad = duplicate(o);
    bad.cursor.0 = 1;
    mutations.push(("wrong-cursor", bad));
    let mut bad = duplicate(o);
    bad.ops.push(TermOp::ClearVisibleAndScrollback);
    mutations.push(("unauthorized-purge", bad));
    mutations
}

#[test]
fn audit_normal_state_corruption_matrix() {
    let mut valid = 0;
    let mut corruptions = 0;
    let mut missed = vec![];
    for floor in 0..=2 {
        for kinds in [
            vec![Cement::Unique; 3],
            vec![Cement::Unique, Cement::Blank, Cement::Unique],
            vec![Cement::Unique, Cement::Repeat, Cement::Unique],
        ] {
            let mut m = Reference::new(8, floor);
            for kind in kinds {
                m.append(kind);
            }
            m.drawn();
            for shell_banked in 0..=floor as usize {
                for banked in 0..=m.retained.len() {
                    if banked > 0 && shell_banked != floor as usize {
                        continue;
                    }
                    let o = fixture(&m, shell_banked, banked);
                    verdict(&m, &o, &Transition::default()).unwrap();
                    valid += 1;
                    for (name, bad) in mutations(&o) {
                        corruptions += 1;
                        if verdict_against(&m, &bad, &Transition::default(), &o).is_ok() {
                            missed.push(format!("{name}: {:?} {:?}", bad.history, bad.screen));
                        }
                    }
                }
            }
        }
    }
    eprintln!(
        "normal matrix: {valid} valid accepted; {corruptions} corruptions; {} missed",
        missed.len()
    );
    assert!(missed.is_empty(), "{missed:#?}");
}

/// An observation where an overlay is covering rows: history holds a prefix, the
/// band shows `shown` of what is left, and the rest is nowhere.
fn covered_fixture(m: &Reference, shell_banked: usize, banked: usize, shown: usize) -> Observation {
    let shell = if m.shell_alive {
        m.surviving_shell()
    } else {
        vec![]
    };
    let mut history: Vec<String> = shell[..shell_banked]
        .iter()
        .map(|s| s.to_string())
        .collect();
    history.extend(m.retained[..banked].iter().map(|r| r.text.clone()));
    let mut screen: Vec<String> = shell[shell_banked..]
        .iter()
        .map(|s| s.to_string())
        .collect();
    screen.extend(
        m.retained[banked..banked + shown]
            .iter()
            .map(|r| r.text.clone()),
    );
    screen.extend(m.volatile_texts());
    assert!(screen.len() <= m.size.height as usize);
    screen.resize(m.size.height as usize, String::new());
    observation(m, history, screen)
}

/// The corruption matrix over *covered* states — the ones the normal matrix cannot
/// reach, where some retained rows are legitimately nowhere.
///
/// The transition states exactly what it covered, which is the most permissive
/// honest framing: even granting that this frame covered every row now missing,
/// losing one more must fail. Two gaps lived in this region because nothing
/// bounded it — an unchanged repaint erased its whole visible band, and a pane
/// growing under an unchanged overlay deleted a visible row.
///
/// Every row is unique here, and that is a limit rather than a convenience: while
/// coverage is hiding rows, deleting a visible row from a transcript that also
/// contains a *blank* retained row leaves a screen that is a valid rendering of a
/// different legitimate state — the blank one shown, the deleted one covered. No
/// oracle over rendered text can separate those.
/// `audit_a_blank_retained_row_hides_a_deletion_under_coverage` pins that, so the
/// limit is stated rather than left implicit in this fixture's choice of rows, and
/// `audit_covered_state_history_matrix` keeps the blank fixtures under every
/// corruption the ambiguity does not swallow.
#[test]
fn audit_covered_state_corruption_matrix() {
    let mut valid = 0;
    let mut corruptions = 0;
    let mut missed = vec![];
    // The overlay height is what varies the band's room; how many rows are shown
    // then follows from occupancy, and is not swept independently. A fixture showing
    // fewer rows than the band has room for is not a state the driver produces, and
    // generating one taught the matrix to accept a loss the room does not force.
    for floor in 0..=1usize {
        for overlay in 1..=6usize {
            for cement in 2..=4usize {
                let mut m = Reference::new(8, floor as u16);
                for _ in 0..cement {
                    m.append(Cement::Unique);
                }
                m.drawn();
                m.overlay = overlay;
                for banked in 0..=cement {
                    if banked > 0 && floor > 0 {
                        continue;
                    }
                    let owed = cement - banked;
                    let shown = owed.min(m.band_room(0));
                    let transition = Transition::default();
                    let o = covered_fixture(&m, 0, banked, shown);
                    verdict(&m, &o, &transition).unwrap_or_else(|failure| {
                        panic!(
                            "a correct covered observation was rejected \
                             (floor={floor} overlay={overlay} cement={cement} \
                             banked={banked} shown={shown}): {failure}"
                        )
                    });
                    valid += 1;
                    let mut corrupted = mutations(&o);
                    // And the sharpest one: erase the whole visible band. The room
                    // forces `owed - shown` rows away and no more, so every shown
                    // row is still owed.
                    if shown > 0 {
                        let mut bad = duplicate(&o);
                        for row in &mut bad.screen {
                            if m.retained
                                .iter()
                                .any(|r| r.text == *row && !r.text.is_empty())
                            {
                                row.clear();
                            }
                        }
                        corrupted.push(("erase-band", bad));
                    }
                    for (name, bad) in corrupted {
                        corruptions += 1;
                        if verdict_against(&m, &bad, &transition, &o).is_ok() {
                            missed.push(format!(
                                "{name} (overlay={overlay} banked={banked} shown={shown}): \
                                 {:?} {:?}",
                                bad.history, bad.screen
                            ));
                        }
                    }
                }
            }
        }
    }
    eprintln!(
        "covered matrix: {valid} valid accepted; {corruptions} corruptions; {} missed",
        missed.len()
    );
    assert!(missed.is_empty(), "{missed:#?}");
}

/// Covered states whose transcript contains blank rows, under every corruption the
/// blank-row ambiguity does not swallow: history is an exact sequence either way,
/// and a duplicated or reordered row is observable however many blanks there are.
///
/// Repeated tokens included. They were excluded while the allowance was a band
/// delta, because a duplicated row whose token another retained row carries read as
/// both copies being shown with a third row covered. Occupancy closes that: a band
/// with room for one row cannot be showing two, whatever they say.
#[test]
fn audit_covered_state_history_matrix() {
    let mut valid = 0;
    let mut corruptions = 0;
    let mut missed = vec![];
    for overlay in 1..=6usize {
        for kinds in [
            vec![Cement::Unique, Cement::Blank, Cement::Unique],
            vec![Cement::Blank, Cement::Unique, Cement::Blank],
            vec![Cement::Unique, Cement::Repeat, Cement::Blank],
            vec![Cement::Repeat, Cement::Unique, Cement::Repeat],
        ] {
            let mut m = Reference::new(8, 0);
            for kind in &kinds {
                m.append(*kind);
            }
            m.drawn();
            m.overlay = overlay;
            let room = m.band_room(0);
            for banked in 0..=kinds.len() {
                // The room decides how many are shown, as in the matrix above.
                {
                    let shown = (kinds.len() - banked).min(room);
                    let transition = Transition::default();
                    let o = covered_fixture(&m, 0, banked, shown);
                    verdict(&m, &o, &transition).unwrap_or_else(|failure| {
                        panic!("a correct covered observation was rejected: {failure}")
                    });
                    valid += 1;
                    for (name, bad) in mutations(&o) {
                        if name == "delete-screen" {
                            continue;
                        }
                        corruptions += 1;
                        if verdict_against(&m, &bad, &transition, &o).is_ok() {
                            missed.push(format!(
                                "{name} (overlay={overlay} banked={banked} shown={shown}): \
                                 {:?} {:?}",
                                bad.history, bad.screen
                            ));
                        }
                    }
                }
            }
        }
    }
    eprintln!(
        "covered history matrix: {valid} valid accepted; {corruptions} corruptions; {} missed",
        missed.len()
    );
    assert!(missed.is_empty(), "{missed:#?}");
}

/// A band that narrows with no overlay up covers nothing: its top rows are evicted
/// into native scrollback, where history's exact prefix accounts for them.
///
/// This is what makes the one loss rule say "nothing is missing" at an unobscured
/// checkpoint. Without it a frame that grew its block would arrive with an
/// allowance, and erasing a visible row would pass — there being no separate clause
/// left to catch it.
#[test]
fn audit_an_uncovered_frame_that_narrows_its_band_covers_nothing() {
    let mut s = Scenario::new(6, 0);
    for _ in 0..3 {
        s.step(Action::Append(Cement::Unique)).unwrap();
    }
    let previous_history = s.history_rows().to_vec();
    let previous_screen = s.screen_rows().to_vec();

    // Two more live rows in one frame: the band goes from five rows to three with
    // no overlay anywhere.
    s.step(Action::Change(Change::GrowLive)).unwrap();
    s.step(Action::Change(Change::GrowLive)).unwrap();
    let t = s.drive(Action::Draw).unwrap();

    let mut o = s.observe();
    check(&s.model, &o, &t, &previous_history, &previous_screen)
        .expect("the driver's own frame must be accepted");
    let erased = o.screen.iter().filter(|row| row.starts_with('t')).count();
    assert!(erased > 0, "no visible transcript row to erase");
    for row in &mut o.screen {
        if row.starts_with('t') {
            row.clear();
        }
    }
    assert!(
        check(&s.model, &o, &t, &previous_history, &previous_screen).is_err(),
        "erasing {erased} visible rows passed on a frame that covered nothing"
    );
}

/// The limit the deletion matrix works around, stated outright and measured.
///
/// While an overlay is hiding rows, a blank retained row makes a deleted visible
/// row unobservable: the screen left behind is a valid rendering of the state where
/// the blank row is the one shown and the deleted row is the one covered. That is
/// not a defect the oracle could fix — it is what comparing rendered text can
/// establish.
///
/// The repeated-token half of this was a limit too, and is not one any more: the
/// occupancy bound closed it, because a band with room for one row cannot be showing
/// two whatever they say. So the history matrix runs repeats again. This probe is
/// what would say the same about blanks — it fails if the deletion becomes
/// observable, which is the signal to widen that matrix too.
#[test]
fn audit_a_blank_retained_row_hides_a_deletion_under_coverage() {
    // Room for one of the two rows, so exactly one is unavoidably covered.
    let mut m = Reference::new(3, 0);
    m.append(Cement::Unique);
    m.append(Cement::Blank);
    m.drawn();
    m.overlay = 1;
    assert_eq!(m.band_room(0), 1);
    let transition = Transition {
        ..Transition::default()
    };

    let shown = covered_fixture(&m, 0, 0, 1);
    verdict(&m, &shown, &transition).unwrap();
    assert_eq!(shown.screen[0], m.retained[0].text);

    let mut deleted = duplicate(&shown);
    deleted.screen[0].clear();
    assert!(
        verdict(&m, &deleted, &transition).is_ok(),
        "the ambiguity is gone; the covered matrix may use blank rows for deletions too"
    );

    // Without the blank row the same deletion is caught, which is what confines
    // the limit to transcripts that contain one.
    let mut unique = Reference::new(3, 0);
    unique.append(Cement::Unique);
    unique.append(Cement::Unique);
    unique.drawn();
    unique.overlay = 1;
    let shown = covered_fixture(&unique, 0, 0, 1);
    verdict(&unique, &shown, &transition).unwrap();
    let mut deleted = duplicate(&shown);
    deleted.screen[0].clear();
    assert!(
        verdict(&unique, &deleted, &transition).is_err(),
        "a deleted visible row went unnoticed with no blank row to explain it"
    );
}

/// The same matrix for a preview: the band may float above the block, and nothing
/// else is forgiven.
///
/// Rows already absent are carried in rather than re-covered, which is the state
/// the double-spend gap lived in: a preview that covers nothing may lose nothing.
#[test]
fn audit_preview_state_corruption_matrix() {
    let mut valid = 0;
    let mut corruptions = 0;
    let mut missed = vec![];
    for overlay in 1..=2usize {
        for cement in 2..=4usize {
            for gap in 0..=1usize {
                let mut m = Reference::new(8, 0);
                for _ in 0..cement {
                    m.append(Cement::Unique);
                }
                m.drawn();
                m.overlay = overlay;
                let room = (m.size.height as usize).saturating_sub(overlay + m.live + gap);
                for shown in 0..=cement.min(room) {
                    let hidden = cement - shown;
                    let transition = Transition {
                        band_unsettled: true,
                        absent_before: (shown..cement).collect(),
                        ..Transition::default()
                    };
                    let mut screen: Vec<String> =
                        m.retained[..shown].iter().map(|r| r.text.clone()).collect();
                    screen.extend(std::iter::repeat_n(String::new(), gap));
                    screen.extend(m.volatile_texts());
                    screen.resize(m.size.height as usize, String::new());
                    let o = observation(&m, vec![], screen);
                    verdict(&m, &o, &transition).unwrap_or_else(|failure| {
                        panic!(
                            "a correct preview observation was rejected \
                             (overlay={overlay} cement={cement} gap={gap} shown={shown} \
                             hidden={hidden}): {failure}"
                        )
                    });
                    valid += 1;
                    for (name, bad) in mutations(&o) {
                        corruptions += 1;
                        if verdict_against(&m, &bad, &transition, &o).is_ok() {
                            missed.push(format!(
                                "{name} (overlay={overlay} gap={gap} shown={shown}): {:?} {:?}",
                                bad.history, bad.screen
                            ));
                        }
                    }
                }
            }
        }
    }
    eprintln!(
        "preview matrix: {valid} valid accepted; {corruptions} corruptions; {} missed",
        missed.len()
    );
    assert!(missed.is_empty(), "{missed:#?}");
}

#[test]
fn audit_preview_does_not_excuse_deletion_or_wrong_cursor() {
    let m = model(6, &[Cement::Unique; 2], 0);
    let o = fixture(&m, 0, 0);
    let t = Transition {
        band_unsettled: true,
        ..Transition::default()
    };
    verdict(&m, &o, &t).unwrap();
    let mut missed = vec![];
    for (name, bad) in [
        ("lost cement", {
            let mut b = duplicate(&o);
            b.screen[0].clear();
            b
        }),
        ("lost live", {
            let mut b = duplicate(&o);
            b.screen[2].clear();
            b
        }),
        ("wrong cursor", {
            let mut b = duplicate(&o);
            b.cursor.0 = 1;
            b
        }),
        ("all rows erased", {
            let mut b = duplicate(&o);
            b.screen.fill(String::new());
            b
        }),
        ("duplicate unbanked cement", {
            let mut b = duplicate(&o);
            b.screen[5] = b.screen[0].clone();
            b
        }),
    ] {
        if verdict(&m, &bad, &t).is_ok() {
            missed.push(name);
        }
    }
    assert!(missed.is_empty(), "preview accepted: {missed:?}");
}

#[test]
fn audit_resize_suspension_does_not_survive_a_completed_close() {
    let mut s = Scenario::new(6, 0);
    for a in [
        Action::Append(Cement::Unique),
        Action::Append(Cement::Unique),
        Action::Append(Cement::Unique),
        Action::OpenOverlay(9),
        Action::Reshape(4, ReplayScope::Complete),
        Action::CloseOverlay,
    ] {
        s.step(a).unwrap();
    }
    let mut o = s.observe();
    verdict(&s.model, &o, &Transition::default()).unwrap();
    for row in &mut o.screen {
        if row.starts_with('t') {
            row.clear();
        }
    }
    assert!(
        verdict(&s.model, &o, &Transition::default()).is_err(),
        "accepted erasing the restored transcript after the overlay closed"
    );
}

/// Rows a shrink clipped are excused by the band the shrink left, and a fresh
/// notice is not among them: it arrived after the clip and the band has room.
#[test]
fn audit_a_clipped_band_cannot_excuse_a_new_notice() {
    let mut m = model(4, &[Cement::Unique; 2], 1);
    m.append(Cement::Unique);
    m.drawn();
    let rows: Vec<_> = m.retained.iter().map(|r| r.text.clone()).collect();
    let t = Transition {
        owed_notice: Some(m.retained[2].id),
        // Two rows were absent when this frame ran, and it carries fresh cement — so
        // the repaint replaces the band and either of them may come back with it.
        absent_before: vec![0, 1],
        redraws_band: true,
        ..Transition::default()
    };
    let o = observation(
        &m,
        vec![],
        vec![rows[1].clone(), rows[2].clone(), "O1".into(), "L1".into()],
    );
    verdict(&m, &o, &t).unwrap();
    let bad = observation(
        &m,
        vec![],
        vec![String::new(), String::new(), "O1".into(), "L1".into()],
    );
    assert!(
        verdict(&m, &bad, &t).is_err(),
        "accepted losing a newly appended notice, not a row clipped by resize"
    );
}

#[test]
fn audit_coverage_cannot_erase_an_existing_band_on_repaint() {
    let mut s = Scenario::new(4, 0);
    for _ in 0..10 {
        s.step(Action::Append(Cement::Unique)).unwrap();
    }
    for a in [
        Action::GrowLive,
        Action::ShrinkLive,
        Action::OpenOverlay(1),
        Action::RepaintOverlay,
    ] {
        s.step(a).unwrap();
    }
    let mut o = s.observe();
    verdict(&s.model, &o, &Transition::default()).unwrap();
    eprintln!(
        "coverage before corruption: history={:?} screen={:?}",
        o.history, o.screen
    );
    for row in &mut o.screen {
        if row.starts_with('t') {
            row.clear();
        }
    }
    assert!(
        verdict(&s.model, &o, &Transition::default()).is_err(),
        "accepted clearing all displayed transcript in an unchanged short overlay"
    );
}

#[test]
fn audit_notification_rejects_io_even_if_final_rows_match() {
    let m = model(4, &[Cement::Unique], 0);
    let o = fixture(&m, 0, 0);
    let t = Transition {
        silent: true,
        ..Transition::default()
    };
    check(&m, &o, &t, &o.history, &o.screen).unwrap();
    let mut bad = duplicate(&o);
    bad.ops.push(TermOp::ClearVisibleAndScrollback);
    assert!(
        check(&m, &bad, &t, &o.history, &o.screen).is_err(),
        "notification accepted purge followed by recreation of identical rows"
    );
}

/// A bounded replay leaves no canonical offset, which used to license history
/// skipping a covered row. It licenses nothing now: the driver refuses the frame
/// and the coordinator replaces history, so the exact sequence is the only
/// accepted one here too.
#[test]
fn audit_a_bounded_replay_does_not_license_a_gap_in_history() {
    let mut m = model(4, &[Cement::Unique; 5], 1);
    m.reconstruct(ReplayScope::Bounded);
    m.append(Cement::Unique);
    m.drawn();
    let rows: Vec<_> = m.retained.iter().map(|r| r.text.clone()).collect();
    let o = observation(
        &m,
        vec![rows[0].clone(), rows[1].clone()],
        vec![rows[2].clone(), rows[3].clone(), "O1".into(), "L1".into()],
    );
    verdict(&m, &o, &Transition::default()).unwrap();

    let mut skipped = duplicate(&o);
    skipped.history[1] = rows[2].clone();
    skipped.screen[0] = rows[3].clone();
    skipped.screen[1] = String::new();
    assert!(
        verdict(&m, &skipped, &Transition::default()).is_err(),
        "accepted history skipping a retained row after a bounded replay"
    );

    let mut twice = duplicate(&o);
    twice.screen[0] = rows[1].clone();
    assert!(
        verdict(&m, &twice, &Transition::default()).is_err(),
        "accepted a unique row banked and displayed twice"
    );
}

#[test]
fn audit_failure_injection_tracks_actual_failure() {
    let mut baseline = Scenario::new(5, 0);
    baseline.driver.backend_mut().arm(usize::MAX);
    baseline.step(Action::Append(Cement::Unique)).unwrap();
    let final_command = baseline.driver.backend().commands;
    let mut s = Scenario::new(5, 0);
    s.step(Action::FailDuring(Mutation::Append, final_command))
        .unwrap();
    assert!(s.driver.backend().commands >= final_command);
    assert!(
        s.halted,
        "the injected error was swallowed, but FailDuring treated it as not injected"
    );
}

#[test]
fn audit_preview_real_entry_point_keeps_live_and_cement() {
    let mut s = Scenario::new(4, 0);
    s.step(Action::Append(Cement::Unique)).unwrap();
    s.step(Action::Append(Cement::Unique)).unwrap();
    s.step(Action::Preview(6)).unwrap();
    assert!(
        s.screen.iter().any(|row| row == "L1"),
        "the oracle accepted a preview with no composer"
    );
    for row in &s.model.retained {
        assert!(
            s.screen.contains(&row.text) || s.history.contains(&row.text),
            "the oracle accepted deletion of {}",
            row.text
        );
    }
}

#[test]
fn audit_partial_frame_still_rejects_known_forbidden_history() {
    let m = model(4, &[Cement::Unique; 2], 0);
    let o = fixture(&m, 0, 1);
    let t = Transition {
        partial: true,
        ..Transition::default()
    };
    verdict(&m, &o, &t).unwrap();
    for forbidden in ["L1", "invented"] {
        let mut bad = duplicate(&o);
        bad.history.push(forbidden.into());
        assert!(
            verdict(&m, &bad, &t).is_err(),
            "partial frame accepted {forbidden}"
        );
    }
    let mut bad = duplicate(&o);
    bad.ops.push(TermOp::ClearVisibleAndScrollback);
    assert!(verdict(&m, &bad, &t).is_err());
    assert!(check(&m, &o, &t, &["different".into()], &o.screen).is_err());
}

#[test]
fn audit_generations_reject_old_shell_and_omitted_rows() {
    let mut m = Reference::new(8, 1);
    for _ in 0..5 {
        m.append(Cement::Unique);
    }
    let old_shell = m.shell[0].text.clone();
    let omitted = m.canonical[2].text.clone();
    m.reconstruct(ReplayScope::Bounded);
    let o = fixture(&m, 0, 0);
    verdict(&m, &o, &Transition::default()).unwrap();
    for forbidden in [old_shell, omitted] {
        let mut bad = duplicate(&o);
        bad.screen[0] = forbidden.clone();
        assert!(
            verdict(&m, &bad, &Transition::default()).is_err(),
            "old row resurrected: {forbidden}"
        );
    }
}

#[test]
fn audit_dead_shell_does_not_relax_coverage_in_a_new_generation() {
    let mut m = Reference::new(4, 2);
    m.append(Cement::Unique);
    m.append(Cement::Unique);
    m.reconstruct(ReplayScope::Complete);
    m.overlay = 1;
    let o = fixture(&m, 0, 0);
    verdict(&m, &o, &Transition::default()).unwrap();
    let mut bad = duplicate(&o);
    bad.screen[0].clear();
    bad.screen[1].clear();
    assert!(
        verdict(&m, &bad, &Transition::default()).is_err(),
        "shell rows erased by reconstruction still disable everything_fits"
    );
}

#[test]
fn audit_fresh_blank_under_overlay_keeps_its_position() {
    let mut s = Scenario::new(4, 0);
    for _ in 0..5 {
        s.step(Action::Append(Cement::Unique)).unwrap();
    }
    s.step(Action::OpenOverlay(1)).unwrap();
    let transition = s.drive(Action::Append(Cement::Blank)).unwrap();
    let mut o = s.observe();
    verdict(&s.model, &o, &transition).unwrap();
    assert!(o.screen[0].starts_with('t') && o.screen[1].is_empty());
    eprintln!(
        "blank before corruption: history={:?} screen={:?}",
        o.history, o.screen
    );
    o.screen.swap(0, 1);
    assert!(
        verdict(&s.model, &o, &transition).is_err(),
        "accepted moving the fresh blank above the older row instead of below it"
    );
}

#[test]
fn audit_nonfiring_injection_keeps_the_normal_notice_obligation() {
    let mut s = Scenario::new(4, 0);
    for _ in 0..10 {
        s.step(Action::Append(Cement::Unique)).unwrap();
    }
    s.step(Action::OpenOverlay(1)).unwrap();
    let t = s.drive(Action::FailDuring(Mutation::Append, 39)).unwrap();
    assert!(
        !t.partial && !s.halted,
        "this probe requires the failure index not to fire"
    );
    let mut o = s.observe();
    verdict(&s.model, &o, &t).unwrap();
    assert_eq!(o.screen[1], s.model.retained.last().unwrap().text);
    o.screen[1] = o.screen[0].clone();
    o.screen[0].clear();
    assert!(
        verdict(&s.model, &o, &t).is_err(),
        "a successful FailDuring(Append) lost Append's notice obligation"
    );
}

/// A frame that repairs the transcript owes every row back, so it may cover
/// nothing: after it, erasing a row is a failure again.
///
/// Both repairs count — the close redraws every non-banked retained row from the
/// canonical frame, and a replay places them itself — and the fixture reaches each
/// one from a state where rows *are* legitimately absent, so a repair that left
/// the allowance standing would be accepted.
#[test]
fn audit_a_repair_leaves_nothing_covered() {
    // Each case reaches a state where a row is legitimately absent — the overlay
    // covered it and shrinking back does not redraw it — and then repairs.
    let cases: [(u16, Vec<Action>, Vec<Action>, Action); 3] = [
        (
            3,
            vec![Action::OpenOverlay(2)],
            vec![],
            Action::CloseOverlay,
        ),
        (
            3,
            vec![Action::OpenOverlay(2)],
            vec![],
            Action::Reconstruct(ReplayScope::Complete),
        ),
        // A close that *narrows* the band in the same frame: the block grows as the
        // overlay goes. The restore banks whatever no longer fits rather than
        // covering it, so this close owes every row back too — and it is the only
        // shape where a close has a band delta at all.
        (
            4,
            vec![Action::OpenOverlay(3)],
            vec![
                Action::Change(Change::GrowLive),
                Action::Change(Change::GrowLive),
                Action::Change(Change::Overlay(0)),
            ],
            Action::Draw,
        ),
    ];
    for (height, open, setup, repair) in cases {
        let mut s = Scenario::new(height, 0);
        for action in &open {
            s.step(*action).unwrap();
        }
        s.step(Action::Append(Cement::Unique)).unwrap();
        // Shrinking the overlay gives the band a row that nothing redraws into, so
        // the row stays absent and the allowance that explains it stays live.
        s.step(Action::ResizeOverlay(1)).unwrap();
        assert!(
            !s.absent_rows().is_empty(),
            "no row is absent, so {repair:?} proves nothing about the allowance"
        );
        for action in &setup {
            s.step(*action).unwrap();
        }

        // Driven rather than stepped, so the repair's *own* transition is what the
        // corruption below is judged against: an allowance it carried in would
        // excuse erasing exactly the rows it just restored.
        let previous_history = s.history_rows().to_vec();
        let previous_screen = s.screen_rows().to_vec();
        let t = s.drive(repair).unwrap();
        let mut o = s.observe();
        let absent = check(&s.model, &o, &t, &previous_history, &previous_screen).unwrap_or_else(
            |failure| panic!("the driver's own {repair:?} was rejected: {failure}"),
        );
        assert_eq!(
            absent,
            Some(Vec::new()),
            "{repair:?} repaired the rows and the oracle still records them absent"
        );
        // A repair owes every row back, so it carries no absence in. Checked on the
        // transition as well as on the rows, because a carried absence is only
        // visible once something goes missing — and in a pane this small it can
        // carry more rows than the band has room to lose.
        assert!(
            t.absent_before.is_empty(),
            "{repair:?} carried absences it owes back"
        );

        let erased = o.screen.iter().filter(|row| row.starts_with('t')).count();
        assert!(
            erased > 0,
            "{repair:?} restored no visible row, so erasing one proves nothing"
        );
        for row in &mut o.screen {
            if row.starts_with('t') {
                row.clear();
            }
        }
        assert!(
            check(&s.model, &o, &t, &previous_history, &previous_screen).is_err(),
            "{repair:?} carried an allowance that excused erasing the {erased} rows it restored"
        );
    }
}

/// The whole visible band erased by a frame that changed nothing. An overlay was
/// already covering two rows, so neither "nothing is covered" nor "everything
/// fits" applied — and between them nothing bounded how much more could vanish.
#[test]
fn audit_an_unchanged_overlay_cannot_erase_its_whole_visible_band() {
    let mut s = Scenario::new(6, 0);
    for _ in 0..5 {
        s.step(Action::Append(Cement::Unique)).unwrap();
    }
    s.step(Action::OpenOverlay(2)).unwrap();
    let previous_history = s.history.clone();
    let previous_screen = s.screen.clone();
    let t = s.drive(Action::RepaintOverlay).unwrap();
    let good = s.observe();
    check(&s.model, &good, &t, &previous_history, &previous_screen)
        .expect("the driver's own repaint must be accepted");

    let mut bad = duplicate(&good);
    for row in &mut bad.screen {
        if row.starts_with('t') {
            row.clear();
        }
    }
    assert!(
        check(&s.model, &bad, &t, &previous_history, &previous_screen).is_err(),
        "an unchanged overlay accepted deleting every displayed transcript row: {:?} -> {:?}",
        good.screen,
        bad.screen
    );
}

/// Coverage spent twice. Two rows were already covered, and the capacity deficit
/// that explains them was then granted again as an allowance for a *new*
/// disappearance — even though a pane growing under an unchanged overlay covers
/// nothing further.
#[test]
fn audit_a_growing_pane_cannot_spend_existing_coverage_twice() {
    let mut s = Scenario::new(6, 0);
    for _ in 0..5 {
        s.step(Action::Append(Cement::Unique)).unwrap();
    }
    s.step(Action::OpenOverlay(2)).unwrap();
    let previous_history = s.history.clone();
    let previous_screen = s.screen.clone();
    let t = s.drive(Action::Preview(7)).unwrap();
    let good = s.observe();
    check(&s.model, &good, &t, &previous_history, &previous_screen)
        .expect("the driver's own preview must be accepted");

    let mut bad = duplicate(&good);
    let first = bad
        .screen
        .iter()
        .position(|row| row.starts_with('t'))
        .expect("the preview leaves transcript rows on screen");
    bad.screen[first].clear();
    assert!(
        check(&s.model, &bad, &t, &previous_history, &previous_screen).is_err(),
        "a growing pane under an unchanged overlay accepted deleting a visible row: \
         {:?} -> {:?}",
        good.screen,
        bad.screen
    );
}

/// A transition-driven corruption: the scenario runs, then its own output is
/// corrupted and judged against its own transition.
///
/// Every probe below is built this way, because a hand-supplied transition tests
/// the predicate and not the value the producer computes — which is how an
/// allowance that counted spare capacity as coverage went unseen.
fn drive_then_corrupt(
    s: &mut Scenario,
    action: Action,
    corrupt: impl Fn(&Reference, &mut Observation),
    complaint: &str,
) {
    let previous_history = s.history_rows().to_vec();
    let previous_screen = s.screen_rows().to_vec();
    let t = s.drive(action).unwrap();
    let good = s.observe();
    check(&s.model, &good, &t, &previous_history, &previous_screen)
        .unwrap_or_else(|failure| panic!("the driver's own {action:?} was rejected: {failure}"));

    let mut bad = duplicate(&good);
    corrupt(&s.model, &mut bad);
    assert!(
        bad.screen != good.screen || bad.history != good.history,
        "the corruption changed neither history nor screen"
    );
    assert!(
        check(&s.model, &bad, &t, &previous_history, &previous_screen).is_err(),
        "{complaint}: history {:?} -> {:?}, screen {:?} -> {:?}",
        good.history,
        bad.history,
        good.screen,
        bad.screen
    );
}

/// Blank the first transcript row on screen.
fn erase_first_band_row(_m: &Reference, o: &mut Observation) {
    let first = o
        .screen
        .iter()
        .position(|row| row.starts_with('t'))
        .expect("a transcript row is on screen");
    o.screen[first].clear();
}

/// An append into a pane with room for every row covers nothing, so it may not
/// excuse deleting an older row. Counting the appended row as newly covered
/// reopened the hole that "everything fits" used to close.
#[test]
fn audit_an_append_with_spare_room_cannot_erase_an_old_row() {
    let mut s = Scenario::new(8, 0);
    s.step(Action::Append(Cement::Unique)).unwrap();
    s.step(Action::Append(Cement::Unique)).unwrap();
    s.step(Action::OpenOverlay(1)).unwrap();
    drive_then_corrupt(
        &mut s,
        Action::Append(Cement::Unique),
        erase_first_band_row,
        "an append with room for every row excused deleting an old row",
    );
}

/// An overlay opening into spare rows covers nothing either. Counting the band
/// capacity it consumed made it look like coverage.
#[test]
fn audit_an_overlay_opening_into_spare_room_cannot_erase_cement() {
    let mut s = Scenario::new(8, 0);
    s.step(Action::Append(Cement::Unique)).unwrap();
    s.step(Action::Append(Cement::Unique)).unwrap();
    drive_then_corrupt(
        &mut s,
        Action::OpenOverlay(1),
        erase_first_band_row,
        "an overlay that covers no transcript excused deleting a row",
    );
}

/// Which rows are missing, not how many. A grow-only preview covers nothing, so
/// swapping a visible row for a covered one keeps the count and loses a row that
/// nothing authorized hiding.
#[test]
fn audit_a_preview_cannot_exchange_which_rows_are_absent() {
    let mut s = Scenario::new(6, 0);
    for _ in 0..5 {
        s.step(Action::Append(Cement::Unique)).unwrap();
    }
    s.step(Action::OpenOverlay(2)).unwrap();
    drive_then_corrupt(
        &mut s,
        Action::Preview(7),
        |m, o| {
            for index in 0..3 {
                o.screen[index] = m.retained[index + 1].text.clone();
            }
        },
        "a grow-only preview lost a visible row by revealing a covered one",
    );
}

/// And the same with a blank retained row in play. The blank-row ambiguity is a
/// statement about a final snapshot; the transition here says the deleted row was
/// visible before it ran, which is what makes the exchange observable.
#[test]
fn audit_a_preview_cannot_swap_a_visible_row_for_a_covered_blank() {
    let mut s = Scenario::new(3, 0);
    s.step(Action::Append(Cement::Unique)).unwrap();
    s.step(Action::Append(Cement::Blank)).unwrap();
    s.step(Action::OpenOverlay(1)).unwrap();
    drive_then_corrupt(
        &mut s,
        Action::Preview(4),
        erase_first_band_row,
        "a grow-only preview exchanged a visible row for a covered blank",
    );
}

/// An uncovered frame banks rows evicted by a taller live block.
#[test]
fn audit_an_uncovered_frame_cannot_lose_a_newly_banked_row() {
    let mut s = Scenario::new(6, 0);
    for _ in 0..5 {
        s.step(Action::Append(Cement::Unique)).unwrap();
    }
    s.step(Action::Change(Change::GrowLive)).unwrap();
    s.step(Action::Change(Change::GrowLive)).unwrap();
    drive_then_corrupt(
        &mut s,
        Action::Draw,
        |_model, observation| {
            assert_eq!(observation.history.len(), 2);
            observation.history.pop();
        },
        "an uncovered frame lost a newly banked row",
    );
}

/// A canonical repaint replaces coverage inherited from the prior band.
#[test]
fn audit_a_band_redrawn_by_cement_keeps_no_old_loss_credit() {
    let mut s = Scenario::new(8, 0);
    for _ in 0..5 {
        s.step(Action::Append(Cement::Unique)).unwrap();
    }
    s.step(Action::OpenOverlay(7)).unwrap();
    assert_eq!(
        s.absent_rows().len(),
        5,
        "the overlay must be covering every row for this to carry credit"
    );
    // The overlay shrinks back and cement arrives in the same frame, so the repaint
    // has room for all six rows.
    s.step(Action::Change(Change::Overlay(1))).unwrap();
    drive_then_corrupt(
        &mut s,
        Action::Append(Cement::Unique),
        erase_first_band_row,
        "a repaint that restored every row kept the previous coverage as loss credit",
    );
}

#[test]
fn audit_successful_replay_with_short_overlay_preserves_new_history_rows() {
    let mut s = Scenario::new(4, 0);
    for _ in 0..5 {
        s.step(Action::Append(Cement::Unique)).unwrap();
    }
    s.step(Action::OpenOverlay(1)).unwrap();
    let previous_history = s.history_rows().to_vec();
    let previous_screen = s.screen_rows().to_vec();
    let transition = s.drive(Action::Reconstruct(ReplayScope::Complete)).unwrap();
    assert_eq!(transition.authorized, Authorization::Caller);

    let good = s.observe();
    check(
        &s.model,
        &good,
        &transition,
        &previous_history,
        &previous_screen,
    )
    .expect("the replay with a short overlay must be accepted");
    assert!(good.history.len() > previous_history.len());

    let mut bad = duplicate(&good);
    bad.history.pop().expect("the replay banked retained rows");
    assert!(
        check(
            &s.model,
            &bad,
            &transition,
            &previous_history,
            &previous_screen,
        )
        .is_err(),
        "a successful replay lost a newly banked row under a short overlay"
    );
}

#[test]
fn audit_uncovered_live_preview_cannot_lose_newly_banked_history() {
    let mut s = Scenario::new(6, 0);
    for _ in 0..5 {
        s.step(Action::Append(Cement::Unique)).unwrap();
    }
    for _ in 0..3 {
        s.step(Action::Change(Change::GrowLive)).unwrap();
    }
    let previous_history = s.history_rows().to_vec();
    let previous_screen = s.screen_rows().to_vec();
    let transition = s.drive(Action::Preview(7)).unwrap();
    let good = s.observe();
    check(
        &s.model,
        &good,
        &transition,
        &previous_history,
        &previous_screen,
    )
    .expect("the live-only preview must be accepted");
    assert_eq!(good.history.len(), previous_history.len() + 2);

    let mut bad = duplicate(&good);
    bad.history.pop().expect("the preview banked retained rows");
    assert!(
        check(
            &s.model,
            &bad,
            &transition,
            &previous_history,
            &previous_screen,
        )
        .is_err(),
        "an uncovered live-only preview lost a newly banked row"
    );
}

#[test]
fn audit_overlay_growth_during_preview_may_cover_rows() {
    let mut s = Scenario::new(6, 0);
    for _ in 0..5 {
        s.step(Action::Append(Cement::Unique)).unwrap();
    }
    s.step(Action::Change(Change::Overlay(2))).unwrap();
    let previous_history = s.history_rows().to_vec();
    let previous_screen = s.screen_rows().to_vec();
    let transition = s.drive(Action::Preview(7)).unwrap();
    let good = s.observe();
    let absent = check(
        &s.model,
        &good,
        &transition,
        &previous_history,
        &previous_screen,
    )
    .expect("the preview may cover rows when its overlay grows");
    assert!(absent.is_some_and(|rows| !rows.is_empty()));
}

#[test]
fn audit_overlay_close_preview_carries_absence_until_reconstruction() {
    let mut s = Scenario::new(6, 0);
    for _ in 0..5 {
        s.step(Action::Append(Cement::Unique)).unwrap();
    }
    s.step(Action::OpenOverlay(4)).unwrap();
    let carried = s.absent_rows().to_vec();
    assert!(!carried.is_empty());
    s.step(Action::Change(Change::Overlay(0))).unwrap();
    let previous_history = s.history_rows().to_vec();
    let previous_screen = s.screen_rows().to_vec();
    let transition = s.drive(Action::Preview(7)).unwrap();
    let good = s.observe();
    let absent = check(
        &s.model,
        &good,
        &transition,
        &previous_history,
        &previous_screen,
    )
    .expect("a live-only close preview carries rows until reconstruction");
    assert_eq!(absent, Some(carried));
}
