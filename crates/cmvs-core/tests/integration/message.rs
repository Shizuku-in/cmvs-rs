use crate::support::shared_message_wait;
use crate::support::shared_state::SharedState;
use crate::support::shared_windows;
use cmvs_core::{
    format::ps3::Script, host::input::ActionInput, render::message::LineBreakRules,
    render::message::MessageHost, render::message::MessageWindow, render::message::TEXT_OBJECTS,
    render::message::TextObject, render::message::WINDOW_BUTTONS, render::message::WindowButton,
    render::scene::DrawState, render::scene::SceneObject, vm::machine::Machine, vm::machine::Step,
};
use shared_message_wait::SharedMessageWait;
use shared_windows::SharedWindows;

fn script(code: &[u8]) -> Script {
    let mut payload = 0u32.to_le_bytes().to_vec();
    payload.extend(code);
    let mut raw = b"PS2A".to_vec();
    for n in [
        48,
        0,
        0,
        1,
        code.len() as u32,
        0,
        0,
        0,
        0,
        payload.len() as u32,
        0,
    ] {
        raw.extend(n.to_le_bytes());
    }
    raw.extend(payload.iter().map(|b| b.rotate_left(1).wrapping_add(124)));
    Script::decode(&raw).unwrap()
}
/// Pushes `words` bottom first, then issues `command`.
fn call(code: &mut Vec<u8>, command: u16, words: &[u32]) {
    for &word in words {
        code.extend(0x440u16.to_le_bytes());
        code.extend(4u16.to_le_bytes());
        code.extend(word.to_le_bytes());
    }
    code.extend(command.to_le_bytes());
}
fn destroy(slots: &[u32]) -> Vec<u8> {
    let mut code = vec![];
    for &slot in slots {
        call(&mut code, 0x2141, &[slot]);
    }
    code
}
/// 0x215d arguments in push order: logical height/width, height/width, y/x, text, slot.
fn create(code: &mut Vec<u8>, slot: u32, text: u32, rect: [u32; 4]) {
    let [x, y, width, height] = rect;
    call(code, 0x215d, &[720, 1280, height, width, y, x, text, slot]);
}
/// The text object 0x215d leaves after 0x14005d3b0, for a 1280x720 logical size.
fn created_text(position: [i32; 2], size: [u32; 2]) -> TextObject {
    TextObject {
        font_face: Vec::new(),
        face: cmvs_core::host::settings::DEFAULT_FONT_FACE.into(),
        bold: false,
        revision_alpha: false,
        scale_bits: 1.0f32.to_bits(),
        logical_size: [1280, 720],
        position,
        area: [0, 0, size[0] as i32, size[1] as i32],
        cursor: [0, 0],
        ruby_lines: [0; 32],
        layout_scratch: [0; 2],
        glyphs: Vec::new(),
        glyph_size: 27,
        spacing: [0, 0],
        color: 0xff_ffff,
        decoration_color: 0xff_ffff,
        outline_mode: 2,
        glyph_parameter: 0,
        decoration: 0,
        reveal: [0, 0],
        char_delay: 100,
        layer: 1,
        visible: true,
        ruby: false,
        ruby_every_line: false,
        ruby_size: 12,
        ruby_spacing: 0,
        line_break: None,
        glyph_capacity: 196,
    }
}
fn pending(vm: &mut Machine) {
    while !matches!(vm.step().unwrap(), Step::System { .. }) {}
}

#[test]
fn window_immediate_output_uses_global_outline_and_keeps_text_style() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 300, 100]);
    call(&mut code, 0x2154, &[0, 0]);
    let program = script_with_text(&code, b"\x82\xa0\0");
    let mut vm = Machine::new(&program).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    pending(&mut vm);
    assert!(!messages.shared_message(&mut vm).unwrap());
    messages.set_record_output(true);
    let before = messages.text(7).unwrap().outline_mode;
    messages.set_text_settings(cmvs_core::host::settings::TextOutputSettings {
        outline: 1,
        ..Default::default()
    });
    vm.state_mut().set_system_integer(0, 123).unwrap();
    assert!(messages.shared_message(&mut vm).unwrap());
    let text = messages.text(7).unwrap();
    assert_eq!(text.outline_mode, before);
    assert_eq!(text.glyphs.len(), 1);
    assert_eq!(text.glyphs[0].outline[0], 1);
    assert!(text.glyphs[0].shown && !text.glyphs[0].active);
    assert_eq!(vm.stack().len_bytes(), 0);
    assert_eq!(vm.state().system_integer(0), Some(123));
}

#[test]
fn yielding_append_outputs_once_and_does_not_consume_release_or_bypass_reveal() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 300, 100]);
    call(&mut code, 0x2157, &[0, 123, 0]);
    let program = script_with_text(&code, b"\x82\xa0\x82\xa2\0");
    let mut vm = Machine::new(&program).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    messages.set_record_output(true);
    pending(&mut vm);
    vm.state_mut().set_system_integer(0, 456).unwrap();
    let mut input = ActionInput::default();
    input.set(0, false, false, true).unwrap();
    input.set(7, true, false, false).unwrap();
    for _ in 0..3 {
        assert_eq!(
            messages
                .try_record_output(&mut vm, &mut input, message_flags(false, false, true))
                .unwrap(),
            Some(Step::Yield)
        );
        assert!(vm.pending_system().is_some());
        assert_eq!(messages.text(7).unwrap().glyphs.len(), 2);
        assert!(input.released(0));
    }
    messages.advance_frame(1000);
    assert_eq!(
        messages
            .try_record_output(&mut vm, &mut input, message_flags(false, false, true))
            .unwrap(),
        Some(Step::Yield)
    );
    assert!(vm.pending_system().is_none());
    assert_eq!(vm.stack().len_bytes(), 0);
    assert_eq!(vm.state().system_integer(0), Some(456));
}

#[test]
fn shared_append_flow_distinguishes_pending_wait_from_completed_yield() {
    use cmvs_core::{
        profile::Semantics, vm::dispatch, vm::dispatch::Flow, vm::dispatch::Hosts,
        vm::dispatch::TextHosts,
    };
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 300, 100]);
    call(&mut code, 0x2157, &[0, 123, 0]);
    let program = script_with_text(&code, b"\x82\xa0\x82\xa2\0");
    let mut vm = Machine::new(&program).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    messages.set_record_output(true);
    pending(&mut vm);
    let pc = vm.pc();
    let mut input = ActionInput::default();
    for repeat in 1..=3 {
        assert_eq!(
            dispatch::run(
                Semantics::Root,
                &mut vm,
                &mut Hosts {
                    text: Some(TextHosts {
                        messages: &mut messages,
                        input: &mut input,
                        flags: Default::default()
                    }),
                    ..Default::default()
                }
            )
            .unwrap(),
            Some(Flow::Wait)
        );
        assert_eq!(
            (vm.pc(), vm.stack().len_bytes(), vm.repeat_count()),
            (pc, 12, repeat)
        );
        assert_eq!(messages.text(7).unwrap().glyphs.len(), 2);
    }
    messages.advance_frame(1000);
    assert_eq!(
        dispatch::run(
            Semantics::Root,
            &mut vm,
            &mut Hosts {
                text: Some(TextHosts {
                    messages: &mut messages,
                    input: &mut input,
                    flags: Default::default()
                }),
                ..Default::default()
            }
        )
        .unwrap(),
        Some(Flow::Yield)
    );
    assert_eq!(vm.pending_system(), None);
    assert_eq!(
        (vm.pc(), vm.stack().len_bytes(), vm.repeat_count()),
        (pc + 2, 0, 0)
    );
}

#[test]
fn timed_window_wait_ignores_manual_skip_and_auto_flags_and_finishes_without_yield() {
    use cmvs_core::{host::settings::AutoAdvanceSettings, render::message::AutoAdvanceContext};
    for (voice, auto) in [(-1i32, false), (-1, true), (5, false), (5, true)] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 300, 100]);
        call(&mut code, 0x2158, &[voice as u32, 123, 0]);
        let program = script(&code);
        let mut vm = Machine::new(&program).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        pending(&mut vm);
        vm.state_mut().set_system_integer(0, 456).unwrap();
        let mut input = ActionInput::default();
        input.set(0, false, false, true).unwrap();
        input.set(7, true, false, false).unwrap();
        let settings = AutoAdvanceSettings {
            base: 1,
            per_glyph: 0,
            acceleration: 0,
            voice_wait: 0,
            sync_voice: true,
        };
        let backend = cmvs_core::host::audio::RecordingAudio::default();
        let expected = if voice < 0 {
            vec![Step::Yield, Step::Continue]
        } else {
            vec![
                Step::Yield,
                Step::Yield,
                Step::Yield,
                Step::Yield,
                Step::Continue,
            ]
        };
        for step in expected {
            assert_eq!(
                messages
                    .shared_wait_auto(
                        &mut vm,
                        &mut input,
                        message_flags(true, auto, true),
                        AutoAdvanceContext {
                            settings,
                            delta_ms: 50,
                            gesture_result: true,
                            read_eligible: false,
                            audio: &backend
                        }
                    )
                    .unwrap(),
                Some(step)
            );
            assert!(input.released(0));
        }
        assert!(vm.pending_system().is_none());
        assert_eq!(vm.stack().len_bytes(), 0);
        assert_eq!(vm.state().system_integer(0), Some(456));
    }
}

fn run(vm: &mut Machine, messages: &mut MessageHost, commands: usize) {
    for _ in 0..commands {
        pending(vm);
        assert!(messages.shared_message(vm).unwrap());
    }
}

#[test]
fn position_query_returns_moved_window_origin_and_preserves_other_results() {
    let mut code = vec![];
    create(&mut code, 0, 0, [10, (-20i32) as u32, 100, 80]);
    call(&mut code, 0x2180, &[u32::MAX, 0]);
    call(&mut code, 0x214f, &[77, 66, 0]); // Text pen is independent of the window.
    call(&mut code, 0x2150, &[4, 3, 1, 0]); // Relative window move.
    call(&mut code, 0x215e, &[0]);
    let program = script(&code);
    let mut vm = Machine::new(&program).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 4);
    for slot in [0, 3, 4, 5, 6] {
        vm.state_mut().set_system_integer(slot, 99).unwrap();
    }
    run(&mut vm, &mut messages, 1);
    assert_eq!(vm.state().system_integer(1), Some(13));
    assert_eq!(vm.state().system_integer(2), Some((-16i32) as u32));
    for slot in [0, 3, 4, 5, 6] {
        assert_eq!(vm.state().system_integer(slot), Some(99));
    }
    assert_eq!(messages.text(0).unwrap().cursor, [66, 77]);
    assert_eq!(vm.stack().len_bytes(), 0);
    for args in [vec![], vec![8], vec![u32::MAX], vec![1]] {
        let mut code = vec![];
        call(&mut code, 0x215e, &args);
        let program = script(&code);
        let mut vm = Machine::new(&program).unwrap();
        pending(&mut vm);
        let before = (vm.pc(), vm.pending_system(), vm.stack().len_bytes());
        assert!(messages.shared_message(&mut vm).is_err());
        assert_eq!(
            (vm.pc(), vm.pending_system(), vm.stack().len_bytes()),
            before
        );
    }
}

#[test]
fn creation_stores_window_text_and_font_and_pops_all_arguments() {
    let mut code = vec![];
    create(&mut code, 7, 10, [3, u32::MAX, 1280, 54]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    vm.state_mut().set_system_integer(0, 9).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    assert_eq!(vm.stack().len_bytes(), 0);
    assert_eq!(vm.state().system_integer(0), Some(9));
    assert_eq!(
        messages.window(7),
        Some(&MessageWindow {
            text: 10,
            visible: false,
            hidden: false,
            position: [3, -1],
            size: [1280, 54],
            switch_positions: [[3, -1]; 2],
            cursor_mode: 0,
            cursor_offset: [0, 0],
            position_switch: false,
            object: SceneObject::default(),
            buttons: [WindowButton::default(); WINDOW_BUTTONS],
            pressed_button: -1,
            switch_state: 0,
        })
    );
    assert_eq!(messages.text(10), Some(&created_text([3, -1], [1280, 54])));
    assert!(messages.font_present(10));
    assert_eq!(
        (0..TEXT_OBJECTS)
            .filter(|&i| messages.font_present(i))
            .count(),
        1
    );
}

#[test]
fn recreating_a_slot_keeps_the_old_text_and_destruction_keeps_fonts() {
    let mut code = vec![];
    create(&mut code, 2, 4, [0, 0, 100, 50]);
    create(&mut code, 2, 5, [10, 20, 30, 40]);
    // Recreating with its own text index replaces that object in place.
    create(&mut code, 2, 5, [1, 2, 3, 4]);
    code.extend(destroy(&[2]));
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 2);
    assert_eq!(messages.window(2).map(|w| w.text), Some(5));
    // The old window's text object stays in the table, as 0x140075ce0 leaves it.
    assert_eq!(messages.text(4).map(|t| t.area), Some([0, 0, 100, 50]));
    run(&mut vm, &mut messages, 1);
    assert_eq!(messages.text(5).map(|t| t.position), Some([1, 2]));
    run(&mut vm, &mut messages, 1);
    assert!(messages.window(2).is_none());
    assert!(messages.text(5).is_none());
    assert!(messages.text(4).is_some());
    assert!(messages.font_present(4) && messages.font_present(5));
    assert_eq!(vm.stack().len_bytes(), 0);
}

#[test]
fn replacing_a_text_object_used_by_another_window_is_rejected() {
    let mut code = vec![];
    create(&mut code, 0, 3, [0, 0, 10, 10]);
    create(&mut code, 1, 3, [5, 5, 20, 20]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    pending(&mut vm);
    let bytes = vm.stack().len_bytes();
    assert!(messages.shared_message(&mut vm).is_err());
    assert_eq!(vm.pending_system().map(|p| p.1), Some(0x15d));
    assert_eq!(vm.stack().len_bytes(), bytes);
    assert!(messages.window(1).is_none());
    assert_eq!(messages.text(3).map(|t| t.area), Some([0, 0, 10, 10]));
}

/// Modeled on the window 7 setup intproc.ps3 runs after 0x215d (the area differs);
/// arguments are in push order.
fn configure(code: &mut Vec<u8>) {
    call(code, 0x215b, &[0, 7]);
    call(code, 0x2142, &[4, 7]);
    call(code, 0x2143, &[24, 7]);
    call(code, 0x2144, &[0, 0, 7]);
    call(code, 0x2145, &[50, 1200, 2, 40, 7]);
    call(code, 0x2146, &[0xffffff, 0xff00ff, 7]);
    call(code, 0x2147, &[50, 7]);
    call(code, 0x2148, &[350, 1, 7]);
    call(code, 0x2149, &[1, 7]);
}

#[test]
fn setters_update_the_window_and_its_text_object() {
    let mut code = vec![];
    create(&mut code, 7, 10, [0, 0, 1280, 54]);
    configure(&mut code);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    vm.state_mut().set_system_integer(0, 9).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 10);
    assert_eq!(vm.stack().len_bytes(), 0);
    assert_eq!(vm.state().system_integer(0), Some(9));
    assert!(!messages.window(7).unwrap().position_switch);
    assert_eq!(
        messages.text(10),
        Some(&TextObject {
            area: [40, 2, 1200, 50],
            cursor: [40, 2],
            glyph_size: 24,
            color: 0xff00ff,
            decoration_color: 0xffffff,
            decoration: 1,
            reveal: [1, 350],
            char_delay: 50,
            layer: 4,
            ..created_text([0, 0], [1280, 54])
        })
    );
}

#[test]
fn guarded_setters_keep_rejected_values() {
    let mut code = vec![];
    create(&mut code, 0, 2, [0, 0, 100, 20]);
    call(&mut code, 0x2143, &[0, 0]);
    call(&mut code, 0x2143, &[u32::MAX, 0]);
    call(&mut code, 0x2144, &[7, u32::MAX, 0]);
    call(&mut code, 0x2146, &[0x123456, 0x0100_0000, 0]);
    call(&mut code, 0x215b, &[5, 0]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 6);
    let text = messages.text(2).unwrap();
    assert_eq!(text.glyph_size, 27);
    assert_eq!(text.spacing, [0, 7]);
    assert_eq!((text.color, text.decoration_color), (0xffffff, 0x123456));
    assert!(messages.window(0).unwrap().position_switch);
    assert_eq!(vm.stack().len_bytes(), 0);
}

#[test]
fn window_object_commands_rebuild_hide_and_clear_flags() {
    let mut code = vec![];
    create(&mut code, 7, 10, [0, 0, 1280, 54]);
    call(&mut code, 0x2178, &[u32::MAX, 7]);
    call(&mut code, 0x2178, &[5, 7]);
    call(&mut code, 0x217f, &[u32::MAX, 7]);
    call(&mut code, 0x217f, &[5, 7]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 2);
    let object = &messages.window(7).unwrap().object;
    assert_eq!(
        object,
        &SceneObject {
            shown: false,
            ..SceneObject::default()
        }
    );
    run(&mut vm, &mut messages, 1);
    let object = &messages.window(7).unwrap().object;
    // Without a draw state the child starts with no inherited flags, like 0x2022.
    assert_eq!(object.flags, 0xffff_ffff);
    assert_eq!(
        object.children.get(&5),
        Some(&SceneObject {
            flags: 0,
            shown: false,
            ..SceneObject::default()
        })
    );
    run(&mut vm, &mut messages, 2);
    let object = &messages.window(7).unwrap().object;
    assert_eq!(object.flags, 0xffff_feff);
    assert_eq!(object.children[&5].flags, 0);
    assert_eq!(vm.stack().len_bytes(), 0);
}

#[test]
fn window_child_destruction_removes_existing_children_and_ignores_others() {
    let mut code = vec![];
    create(&mut code, 7, 10, [0, 0, 1280, 54]);
    call(&mut code, 0x2178, &[5, 7]);
    call(&mut code, 0x2178, &[6, 7]);
    call(&mut code, 0x2180, &[5, 7]);
    for child in [5, 5, 768, 0x7fff_ffff] {
        call(&mut code, 0x2179, &[child, 7]);
    }
    call(&mut code, 0x2178, &[5, 7]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    vm.state_mut().set_system_integer(0, 9).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 4);
    let before = messages.window(7).unwrap().object.clone();
    assert!(before.children[&5].draw.is_some());
    run(&mut vm, &mut messages, 1);
    let object = &messages.window(7).unwrap().object;
    assert_eq!(object.children.keys().copied().collect::<Vec<_>>(), [6]);
    assert_eq!(object.children[&6], before.children[&6]);
    assert_eq!(
        (object.flags, object.draw.clone()),
        (before.flags, before.draw)
    );
    let after = object.clone();
    // Missing children and children beyond the 768-entry table are quiet no-ops.
    run(&mut vm, &mut messages, 3);
    assert_eq!(messages.window(7).unwrap().object, after);
    assert_eq!(vm.stack().len_bytes(), 0);
    assert_eq!(vm.state().system_integer(0), Some(9));
    // A rebuilt child starts fresh rather than reusing the destroyed state.
    run(&mut vm, &mut messages, 1);
    assert_eq!(messages.window(7).unwrap().object.children[&5].draw, None);
}

#[test]
fn window_draw_commands_reuse_scene_draw_fields() {
    let mut code = vec![];
    create(&mut code, 7, 10, [0, 0, 1280, 54]);
    call(&mut code, 0x2180, &[u32::MAX, 7]);
    call(&mut code, 0x2182, &[54, 1280, 2, 1, u32::MAX, 7]);
    call(&mut code, 0x2183, &[6, 5, u32::MAX, 7]);
    call(&mut code, 0x2184, &[3, u32::MAX, 7]);
    call(&mut code, 0x2185, &[9, 8, u32::MAX, 7]);
    call(&mut code, 0x2178, &[16, 7]);
    call(&mut code, 0x2180, &[16, 7]);
    call(&mut code, 0x2183, &[0, 588, 16, 7]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 2);
    let object = &messages.window(7).unwrap().object;
    assert_eq!(object.draw, Some(DrawState::default()));
    run(&mut vm, &mut messages, 4);
    let words = messages
        .window(7)
        .unwrap()
        .object
        .draw
        .clone()
        .unwrap()
        .snapshot_words();
    assert_eq!(words[2..11], [1, 2, 1280, 54, 8, 9, 5, 6, 3]);
    run(&mut vm, &mut messages, 3);
    let child = &messages.window(7).unwrap().object.children[&16];
    assert_eq!(child.draw.as_ref().unwrap().position_raw(), [588, 0]);
    assert!(!child.shown);
    assert_eq!(vm.stack().len_bytes(), 0);
}

#[test]
fn window_blend_mode_changes_parent_and_child_and_ignores_invalid_values() {
    let mut code = vec![];
    create(&mut code, 0, 0, [0, 0, 10, 10]);
    call(&mut code, 0x2180, &[u32::MAX, 0]);
    call(&mut code, 0x2178, &[5, 0]);
    call(&mut code, 0x2180, &[5, 0]);
    for mode in [0, 1, 2, 3, 4, u32::MAX] {
        call(&mut code, 0x2187, &[mode, u32::MAX, 0]);
        call(&mut code, 0x2187, &[mode, 5, 0]);
    }
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 4);
    for mode in [0, 1, 2, 3, 3, 3] {
        run(&mut vm, &mut messages, 2);
        let object = &messages.window(0).unwrap().object;
        assert_eq!(object.draw.as_ref().unwrap().blend_mode(), mode);
        assert_eq!(
            object.children[&5].draw.as_ref().unwrap().blend_mode(),
            mode
        );
        assert_eq!(vm.stack().len_bytes(), 0);
    }
}

#[test]
fn button_records_store_states_hit_rectangles_and_enable_children() {
    let mut code = vec![];
    create(&mut code, 7, 10, [0, 0, 1280, 54]);
    call(&mut code, 0x2178, &[16, 7]);
    // State 1 of record 0, with a value whose upper bits the 16-bit field drops.
    call(&mut code, 0x2190, &[0, 0x1_0005, 52, 94, 0, 96, 1, 0, 7]);
    call(&mut code, 0x2191, &[52, 94, 0, 0, 0, 7]);
    call(&mut code, 0x2192, &[0, 7]);
    call(&mut code, 0x2192, &[3, 7]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 6);
    let window = messages.window(7).unwrap();
    let mut states = [[0; 6]; 5];
    states[1] = [96, 0, 94, 52, 5, 0];
    assert_eq!(
        window.buttons[0],
        WindowButton {
            enabled: true,
            states,
            hit: [0, 0, 94, 52],
            state_word: 0,
        }
    );
    assert!(window.object.children[&16].shown);
    // Record 3 has no child 19 to show; only the record is enabled.
    assert!(window.buttons[3].enabled);
    assert_eq!(window.object.children.len(), 1);
    assert_eq!(vm.stack().len_bytes(), 0);
}

#[test]
fn moving_a_window_updates_state_zero_object_and_text_positions() {
    let mut code = vec![];
    create(&mut code, 7, 10, [5, 6, 1280, 54]);
    call(&mut code, 0x2180, &[u32::MAX, 7]);
    call(&mut code, 0x2150, &[0, 1186, 0, 7]);
    call(&mut code, 0x2150, &[4, u32::MAX, 1, 7]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 3);
    let window = messages.window(7).unwrap();
    assert_eq!(window.position, [1186, 0]);
    assert_eq!(window.switch_positions, [[1186, 0], [5, 6]]);
    assert_eq!(
        window.object.draw.as_ref().unwrap().position_raw(),
        [1186, 0]
    );
    assert_eq!(messages.text(10).unwrap().position, [1186, 0]);
    run(&mut vm, &mut messages, 1);
    let window = messages.window(7).unwrap();
    assert_eq!(window.position, [1185, 4]);
    assert_eq!(window.switch_positions, [[1185, 4], [5, 6]]);
    assert_eq!(
        window.object.draw.as_ref().unwrap().position_raw(),
        [1185, 4]
    );
    assert_eq!(messages.text(10).unwrap().position, [1185, 4]);
    assert_eq!(vm.stack().len_bytes(), 0);
}

#[test]
fn legacy_text_creation_reselects_named_and_default_faces_only_for_the_inspected_build() {
    for name in ["cmvs-20070119", "cmvs-20071117", "cmvs-20080719"] {
        let profile = cmvs_core::profile::Registry::builtin()
            .profile(name)
            .unwrap();
        let mut code = vec![];
        call(&mut code, 0x2100, &[196, 1, 7]);
        call(&mut code, 0x2100, &[196, 11, 7]);
        call(&mut code, 0x2100, &[196, 0, 7]);
        let script = script_with_text(&code, b"\0MS Gothic\0Other\0");
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::for_profile(profile);
        for face in [b"MS Gothic".as_slice(), b"Other", b""] {
            run(&mut vm, &mut messages, 1);
            let text = messages.text(7).unwrap();
            assert_eq!(text.font_face, face);
            assert_eq!(
                text.face.as_ref(),
                if face.is_empty() {
                    messages.default_face()
                } else {
                    std::sync::Arc::from(face)
                }
                .as_ref()
            );
        }
        let mut wrong_hash = profile.clone();
        wrong_hash.binaries[0].sha256 = [0; 32];
        let mut messages = MessageHost::for_profile(&wrong_hash);
        let mut vm = Machine::new(&script).unwrap();
        pending(&mut vm);
        let before = (vm.pc(), vm.stack().len_bytes());
        assert!(messages.shared_message(&mut vm).is_err());
        assert_eq!((vm.pc(), vm.stack().len_bytes()), before);
        assert!(!messages.font_present(7));
        let mut code = vec![];
        call(&mut code, 0x2100, &[196, 0, 8]);
        let script = script_with_text(&code, b"\0");
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::for_profile(profile);
        pending(&mut vm);
        assert!(messages.shared_message(&mut vm).is_err());
        assert!(!messages.font_present(8));
    }
}

#[test]
fn hassaku_named_fonts_keep_the_twelve_slot_text_table() {
    let profile = cmvs_core::profile::Registry::builtin()
        .profile("cmvs-20101211")
        .unwrap();
    for index in [8, 11, 12] {
        let mut code = vec![];
        call(&mut code, 0x2100, &[196, 1, index]);
        let script = script_with_text(&code, b"\0MS Gothic\0");
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::for_profile(profile);
        pending(&mut vm);
        assert_eq!(messages.shared_message(&mut vm).is_ok(), index < 12);
        if index < 12 {
            assert_eq!(
                messages.text(index as usize).unwrap().face.as_ref(),
                b"MS Gothic"
            );
            assert_eq!(vm.stack().len_bytes(), 0);
        } else {
            assert_eq!(vm.stack().len_bytes(), 12);
        }
    }
    let mut changed = profile.clone();
    for binary in &mut changed.binaries {
        binary.sha256 = [0; 32];
    }
    let mut messages = MessageHost::for_profile(&changed);
    let mut code = vec![];
    call(&mut code, 0x2100, &[196, 1, 11]);
    let script = script_with_text(&code, b"\0MS Gothic\0");
    let mut vm = Machine::new(&script).unwrap();
    pending(&mut vm);
    assert!(messages.shared_message(&mut vm).is_err());
    assert_eq!(vm.stack().len_bytes(), 12);
}

#[test]
fn standalone_text_creation_rejects_unmodeled_arguments_atomically() {
    // Index 12, negative index, a named face, an unverified capacity, a window's text.
    for (words, window) in [
        ([0, 0, 12], false),
        ([0, 0, u32::MAX], false),
        ([0, 1, 3], false),
        ([5, 0, 3], false),
        ([0, 0, 3], true),
    ] {
        let mut code = vec![];
        if window {
            create(&mut code, 0, 3, [0, 0, 10, 10]);
        }
        call(&mut code, 0x2100, &words);
        let script = script_with_text(&code, b"\0MS Gothic\0");
        let mut vm = Machine::new(&script).unwrap();
        vm.state_mut().set_system_integer(0, 9).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, usize::from(window));
        let before = messages.text(3).cloned();
        pending(&mut vm);
        let bytes = vm.stack().len_bytes();
        assert!(messages.shared_message(&mut vm).is_err(), "{words:?}");
        assert_eq!(vm.pending_system().map(|p| p.1), Some(0x100));
        assert_eq!(vm.stack().len_bytes(), bytes);
        assert_eq!(vm.state().system_integer(0), Some(9));
        assert_eq!(messages.text(3).cloned(), before);
        assert_eq!(messages.font_present(3), window);
    }
}

/// A PS2A image whose text segment holds `text`, for 0x211e string references.
fn script_with_text(code: &[u8], text: &[u8]) -> Script {
    let mut payload = 0u32.to_le_bytes().to_vec();
    payload.extend(code);
    payload.extend(text);
    let mut raw = b"PS2A".to_vec();
    for n in [
        48,
        0,
        0,
        1,
        code.len() as u32,
        0,
        text.len() as u32,
        0,
        0,
        payload.len() as u32,
        0,
    ] {
        raw.extend(n.to_le_bytes());
    }
    raw.extend(payload.iter().map(|b| b.rotate_left(1).wrapping_add(124)));
    Script::decode(&raw).unwrap()
}

#[test]
fn encoded_length_skips_controls_and_counts_only_double_byte_ruby_base() {
    for (bytes, expected) in [
        (&b"\0"[..], 0),
        (&b"ABC\xa6\x82\xa0\0"[..], 6),
        (&b"A\\n\\c\\t\\wc\\ws\\wxB\0"[..], 2),
        (&b"{ab\x82\xa0\x82\xa2/ruby\x82\xa4}Z\0"[..], 5),
        (&b"{ascii/ruby}\0"[..], 0),
        (&b"\x82\\\0"[..], 2),
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 300, 100]);
        call(&mut code, 0x2119, &[0, 7]);
        let program = script_with_text(&code, bytes);
        let mut vm = Machine::new(&program).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        let before = messages.text(7).unwrap().clone();
        for i in 1..7 {
            vm.state_mut().set_system_integer(i, 100 + i).unwrap();
        }
        run(&mut vm, &mut messages, 1);
        assert_eq!(vm.state().system_integer(0), Some(expected));
        for i in 1..7 {
            assert_eq!(vm.state().system_integer(i), Some(100 + i));
        }
        assert_eq!(messages.text(7), Some(&before));
        assert_eq!(vm.stack().len_bytes(), 0);
        assert_eq!(vm.pc(), code.len());
    }
}

#[test]
fn recorded_output_only_release_edge_skips_reveal_not_press_edge() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    call(&mut code, 0x2152, &[0, 0, 0]);
    let script = script_with_text(&code, b"A\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    messages.set_record_output(true);
    pending(&mut vm);
    let mut input = ActionInput::default();
    input.set(0, true, true, false).unwrap();
    messages
        .try_record_output(&mut vm, &mut input, wait_flags(false, false))
        .unwrap();
    assert!(vm.pending_system().is_some());
    assert!(messages.text(7).unwrap().glyphs[0].active);
    assert!(input.pressed(0));
    input.set(0, false, false, true).unwrap();
    messages
        .try_record_output(&mut vm, &mut input, wait_flags(false, false))
        .unwrap();
    assert!(vm.pending_system().is_none());
    assert!(!messages.text(7).unwrap().glyphs[0].active);
    assert!(!input.released(0));
}

fn wait_flags(skip: bool, auto: bool) -> cmvs_core::runtime::MessageFlags {
    message_flags(skip, auto, false)
}
/// Flags set through the script commands: 0x22eb skip, 0x22e5 auto advance, 0x2340 bypass.
fn message_flags(skip: bool, auto: bool, bypass: bool) -> cmvs_core::runtime::MessageFlags {
    let mut code = vec![];
    call(&mut code, 0x22eb, &[u32::from(skip), 1]);
    call(&mut code, 0x22e5, &[u32::from(auto), 1]);
    call(&mut code, 0x2340, &[u32::from(bypass)]);
    let program = script(&code);
    let mut vm = Machine::new(&program).unwrap();
    let mut flags = cmvs_core::runtime::MessageFlags::default();
    for _ in 0..3 {
        pending(&mut vm);
        assert!(flags.shared_state(&mut vm).unwrap());
    }
    assert_eq!(flags.bypass(), bypass);
    flags
}

#[test]
fn message_wait_preserves_parameters_shows_pen_cursor_and_advances_on_release() {
    let mut code = vec![];
    create(&mut code, 0, 7, [100, 200, 100, 50]);
    for child in [2, 3] {
        call(&mut code, 0x2178, &[child, 0]);
        call(&mut code, 0x2180, &[child, 0]);
    }
    call(&mut code, 0x2151, &[7, 5, 3, 0]);
    call(&mut code, 0x214f, &[20, 10, 0]);
    call(&mut code, 0x2153, &[u32::MAX, 123, 0]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 7);
    pending(&mut vm);
    let pc = vm.pc();
    let mut input = ActionInput::default();
    input.set_pointer(-1, -1);
    vm.state_mut().set_system_integer(0, 99).unwrap();
    for count in 1..=2 {
        assert_eq!(
            messages
                .shared_wait(&mut vm, &mut input, wait_flags(false, false))
                .unwrap(),
            Some(Step::Yield)
        );
        assert_eq!(vm.pending_system(), Some((pc, 0x153)));
        assert_eq!(vm.stack().len_bytes(), 12);
        assert_eq!(vm.repeat_count(), count);
        for child in messages.window(0).unwrap().object.children.values() {
            assert!(child.shown);
            assert_eq!(&child.draw.as_ref().unwrap().position_raw(), &[15, 27]);
        }
    }
    input.set(0, true, true, false).unwrap();
    messages
        .shared_wait(&mut vm, &mut input, wait_flags(false, false))
        .unwrap();
    assert!(vm.pending_system().is_some());
    assert!(input.pressed(0));
    input.set(0, false, false, true).unwrap();
    input.set(1, true, true, true).unwrap();
    assert_eq!(
        messages
            .shared_wait(&mut vm, &mut input, wait_flags(false, false))
            .unwrap(),
        Some(Step::Continue)
    );
    assert_eq!(vm.pc(), pc + 2);
    assert_eq!(vm.stack().len_bytes(), 0);
    assert_eq!(vm.repeat_count(), 0);
    assert!(!input.released(0));
    assert!(input.pressed(1));
    assert_eq!(vm.state().system_integer(0), Some(99));
    assert!(
        messages
            .window(0)
            .unwrap()
            .object
            .children
            .values()
            .all(|c| !c.shown)
    );
}

#[test]
fn message_wait_button_edges_are_inclusive_and_drag_release_does_not_advance() {
    for outside in [false, true] {
        let mut code = vec![];
        create(&mut code, 0, 7, [100, 200, 100, 100]);
        call(&mut code, 0x2191, &[40, 30, 20, 10, 0, 0]);
        call(&mut code, 0x2192, &[0, 0]);
        call(&mut code, 0x2153, &[u32::MAX, 0, 0]);
        let script = script(&code);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 3);
        pending(&mut vm);
        let mut input = ActionInput::default();
        input.set_pointer(140, 260);
        input.set(0, true, true, false).unwrap();
        messages
            .shared_wait(&mut vm, &mut input, wait_flags(false, false))
            .unwrap();
        assert_eq!(messages.window(0).unwrap().pressed_button, 0);
        if outside {
            input.set_pointer(141, 261);
        }
        input.set(0, false, false, true).unwrap();
        messages
            .shared_wait(&mut vm, &mut input, wait_flags(false, false))
            .unwrap();
        assert!(vm.pending_system().is_some());
        assert!(!input.released(0));
        assert_eq!(messages.window(0).unwrap().pressed_button, -1);
        input.set_pointer(141, 261);
        input.set(0, false, false, true).unwrap();
        messages
            .shared_wait(&mut vm, &mut input, wait_flags(false, false))
            .unwrap();
        assert!(vm.pending_system().is_none());
    }
}

#[test]
fn message_wait_skip_flags_and_actions_complete_without_consuming_other_edges() {
    for (skip, action) in [(true, 1), (false, 7), (false, 8)] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 100, 100]);
        call(&mut code, 0x2153, &[u32::MAX, 0, 0]);
        let script = script(&code);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        pending(&mut vm);
        let mut input = ActionInput::default();
        input.set(action, true, true, true).unwrap();
        assert_eq!(
            messages
                .shared_wait(&mut vm, &mut input, wait_flags(skip, false))
                .unwrap(),
            Some(Step::Continue)
        );
        assert!(vm.pending_system().is_none());
        assert!(input.pressed(action));
        assert!(input.released(action));
    }
}

#[test]
fn message_wait_action_twenty_release_advances_outside_buttons_and_consumes_both_actions() {
    // (hovered, dragged from the button): a drag release consumes action 0 first, but a
    // simultaneous action 20 release still advances.
    for (hovered, dragged) in [(false, false), (true, false), (false, true)] {
        let mut code = vec![];
        create(&mut code, 0, 7, [100, 200, 100, 100]);
        call(&mut code, 0x2191, &[40, 30, 20, 10, 0, 0]);
        call(&mut code, 0x2192, &[0, 0]);
        call(&mut code, 0x2153, &[u32::MAX, 0, 0]);
        let script = script(&code);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 3);
        pending(&mut vm);
        let mut input = ActionInput::default();
        if dragged {
            input.set_pointer(140, 260);
            input.set(0, true, true, false).unwrap();
            messages
                .shared_wait(&mut vm, &mut input, wait_flags(false, false))
                .unwrap();
            assert_eq!(messages.window(0).unwrap().pressed_button, 0);
            input.set(0, false, false, true).unwrap();
        } else {
            // A press edge alone never advances; it is cleared with action 20.
            input.set(0, true, true, false).unwrap();
        }
        input.set_pointer(
            if hovered { 140 } else { 141 },
            if hovered { 260 } else { 261 },
        );
        input.set(20, false, false, true).unwrap();
        input.set(1, true, true, true).unwrap();
        let step = messages
            .shared_wait(&mut vm, &mut input, wait_flags(false, false))
            .unwrap();
        assert!(input.pressed(1) && input.released(1));
        if hovered {
            assert_eq!(step, Some(Step::Yield));
            assert!(vm.pending_system().is_some());
            assert!(input.released(20) && input.pressed(0));
        } else {
            assert_eq!(step, Some(Step::Continue));
            assert!(vm.pending_system().is_none());
            assert!(!input.released(20));
            assert!(!input.pressed(0) && !input.released(0));
            assert_eq!(input.held(0), !dragged);
        }
    }
}

#[test]
fn message_wait_bypass_completes_like_skip_before_auto_advance_without_consuming_input() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    for child in [2, 3] {
        call(&mut code, 0x2178, &[child, 0]);
    }
    call(&mut code, 0x2153, &[u32::MAX, 0, 0]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 3);
    pending(&mut vm);
    let pc = vm.pc();
    let mut input = ActionInput::default();
    input.set(0, true, true, true).unwrap();
    let old = input.clone();
    // Auto advance alone is an explicit barrier; the bypass completes before reaching it.
    assert_eq!(
        messages
            .shared_wait(&mut vm, &mut input, message_flags(false, true, true))
            .unwrap(),
        Some(Step::Continue)
    );
    assert_eq!((vm.pending_system(), vm.pc()), (None, pc + 2));
    assert_eq!(vm.stack().len_bytes(), 0);
    assert_eq!(input, old);
    let window = messages.window(0).unwrap();
    assert!(window.object.children.values().all(|child| !child.shown));
}

#[test]
fn message_wait_hidden_window_ignores_skip_and_preserves_all_input_and_children() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    call(&mut code, 0x214e, &[1, 0]);
    call(&mut code, 0x214c, &[1, 0]);
    call(&mut code, 0x2153, &[u32::MAX, 0, 0]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 3);
    pending(&mut vm);
    let before = messages.window(0).cloned();
    let mut input = ActionInput::default();
    input.set(0, false, false, true).unwrap();
    let old = input.clone();
    assert_eq!(
        messages
            .shared_wait(&mut vm, &mut input, message_flags(true, true, true))
            .unwrap(),
        Some(Step::Yield)
    );
    assert_eq!(messages.window(0), before.as_ref());
    assert_eq!(input, old);
    assert_eq!(vm.stack().len_bytes(), 12);
}

#[test]
fn message_wait_rejects_missing_cursor_draw_and_bad_arguments_atomically() {
    for (auto, child, words) in [
        (false, true, vec![u32::MAX, 0, 0]),
        (false, false, vec![u32::MAX, 0, 8]),
        (false, false, vec![u32::MAX, 0, u32::MAX]),
        (false, false, vec![u32::MAX, 0, 1]),
        (false, false, vec![0, 0]),
        (false, false, vec![0]),
        (false, false, vec![]),
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 100, 100]);
        let mut setup = 1;
        if child {
            call(&mut code, 0x2178, &[2, 0]);
            call(&mut code, 0x2151, &[0, 0, 3, 0]);
            setup += 2;
        }
        call(&mut code, 0x2153, &words);
        let script = script(&code);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, setup);
        pending(&mut vm);
        let before = messages.window(0).cloned();
        let command = vm.pending_system();
        let mut input = ActionInput::default();
        input.set(0, true, true, false).unwrap();
        let old = input.clone();
        assert!(
            messages
                .shared_wait(&mut vm, &mut input, wait_flags(false, auto))
                .is_err()
        );
        assert_eq!(messages.window(0), before.as_ref());
        assert_eq!(vm.pending_system(), command);
        assert_eq!(vm.stack().len_bytes(), words.len() * 4);
        assert_eq!(vm.repeat_count(), 0);
        assert_eq!(input, old);
    }
}

struct AutoVoice {
    playing: bool,
    fail: bool,
}

#[test]
fn read_policy_clears_script_skip_for_unread_and_bypass_overrides_only_eligibility() {
    let mut state = cmvs_core::vm::evaluate::State::default();
    state.set_bit(123, false).unwrap();
    state.set_bit(124, true).unwrap();
    for (read_skip, id, bypass, expected_skip, expected_read) in [
        (true, 123, false, false, false),
        (true, 124, false, true, true),
        (false, 123, false, true, true),
        (true, -1, false, true, true),
        (true, 123, true, false, true),
    ] {
        let flags = message_flags(true, true, bypass);
        let (candidate, read) = flags.prepare_read(&state, id, read_skip).unwrap();
        assert_eq!(candidate.skip(), expected_skip);
        assert_eq!(read, expected_read);
        assert_eq!(candidate.auto_advance(), flags.auto_advance());
        assert_eq!(candidate.bypass(), flags.bypass());
        assert!(flags.skip());
    }
    let flags = message_flags(true, false, false);
    assert!(flags.prepare_read(&state, 125, true).is_err());
    assert!(flags.prepare_read(&state, i32::MAX, true).is_err());
    assert!(flags.skip());
    assert_eq!(state.bits().len(), 2);
}

#[test]
fn unread_wait_blocks_normal_skip_but_force_skip_and_bypass_still_advance() {
    use cmvs_core::{host::settings::AutoAdvanceSettings, render::message::AutoAdvanceContext};
    for (read, action, skip, bypass, expected) in [
        (false, Some(8), false, false, Step::Yield),
        (true, Some(8), false, false, Step::Continue),
        (false, Some(7), false, false, Step::Continue),
        (false, None, true, false, Step::Yield),
        (true, None, true, false, Step::Continue),
        (false, None, false, true, Step::Continue),
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 100, 100]);
        call(&mut code, 0x2153, &[u32::MAX, 123, 0]);
        let script = script(&code);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        pending(&mut vm);
        let mut input = ActionInput::default();
        input.set_pointer(-1, -1);
        if let Some(action) = action {
            input.set(action, true, false, false).unwrap();
        }
        let old = input.clone();
        assert_eq!(
            messages
                .shared_wait_auto(
                    &mut vm,
                    &mut input,
                    message_flags(skip, false, bypass),
                    AutoAdvanceContext {
                        settings: AutoAdvanceSettings::default(),
                        delta_ms: 16,
                        gesture_result: false,
                        read_eligible: read,
                        audio: &AutoVoice {
                            playing: false,
                            fail: true
                        },
                    }
                )
                .unwrap(),
            Some(expected)
        );
        assert_eq!(input, old);
    }
}

#[test]
fn unread_output_can_be_revealed_by_held_skip_while_the_following_wait_still_stops() {
    use cmvs_core::{host::settings::AutoAdvanceSettings, render::message::AutoAdvanceContext};
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 300, 100]);
    call(&mut code, 0x2152, &[0, 123, 0]);
    call(&mut code, 0x2153, &[u32::MAX, 123, 0]);
    let script = script_with_text(&code, b"\x82\xa0\x82\xa2\0");
    let mut vm = Machine::new(&script).unwrap();
    vm.state_mut().set_bit(123, false).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    messages.set_record_output(true);
    pending(&mut vm);
    let (flags, read) = message_flags(true, false, false)
        .prepare_read(vm.state(), 123, true)
        .unwrap();
    assert!(!flags.skip() && !read);
    let mut input = ActionInput::default();
    messages
        .try_record_output(&mut vm, &mut input, flags)
        .unwrap();
    assert!(messages.text(7).unwrap().glyphs.iter().all(|g| g.active));
    input.set(8, true, false, false).unwrap();
    messages
        .try_record_output(&mut vm, &mut input, flags)
        .unwrap();
    assert!(messages.text(7).unwrap().glyphs.iter().all(|g| !g.active));
    pending(&mut vm);
    assert_eq!(
        messages
            .shared_wait_auto(
                &mut vm,
                &mut input,
                flags,
                AutoAdvanceContext {
                    settings: AutoAdvanceSettings::default(),
                    delta_ms: 16,
                    gesture_result: false,
                    read_eligible: read,
                    audio: &AutoVoice {
                        playing: false,
                        fail: true
                    },
                }
            )
            .unwrap(),
        Some(Step::Yield)
    );
    input.set(0, false, false, true).unwrap();
    assert_eq!(
        messages
            .shared_wait_auto(
                &mut vm,
                &mut input,
                flags,
                AutoAdvanceContext {
                    settings: AutoAdvanceSettings::default(),
                    delta_ms: 16,
                    gesture_result: false,
                    read_eligible: read,
                    audio: &AutoVoice {
                        playing: false,
                        fail: true
                    },
                }
            )
            .unwrap(),
        Some(Step::Continue)
    );
}

#[test]
fn pointer_gesture_result_blocks_auto_manual_and_skip_without_advancing_timer() {
    use cmvs_core::{host::settings::AutoAdvanceSettings, render::message::AutoAdvanceContext};
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    call(&mut code, 0x2153, &[3, 0, 0]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    pending(&mut vm);
    let mut input = ActionInput::default();
    input.set_pointer(-1, -1);
    input.set(0, false, false, true).unwrap();
    let audio = AutoVoice {
        playing: true,
        fail: true,
    };
    let context = AutoAdvanceContext {
        settings: AutoAdvanceSettings {
            base: 1,
            sync_voice: false,
            ..Default::default()
        },
        delta_ms: 10000,
        gesture_result: true,
        read_eligible: true,
        audio: &audio,
    };
    assert_eq!(
        messages
            .shared_wait_auto(&mut vm, &mut input, wait_flags(true, true), context)
            .unwrap(),
        Some(Step::Yield)
    );
    assert!(input.released(0));
    input.consume(0);
    for expected in [Step::Yield, Step::Continue] {
        assert_eq!(
            messages
                .shared_wait_auto(
                    &mut vm,
                    &mut input,
                    wait_flags(false, true),
                    AutoAdvanceContext {
                        delta_ms: 50,
                        gesture_result: false,
                        read_eligible: true,
                        ..context
                    }
                )
                .unwrap(),
            Some(expected)
        );
    }
}
impl cmvs_core::host::audio::AudioBackend for AutoVoice {
    fn play(
        &mut self,
        _: &cmvs_core::host::audio::AudioRequest,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        unreachable!()
    }
    fn voice_position(
        &self,
        channel: u8,
    ) -> Result<Option<u32>, Box<dyn std::error::Error + Send + Sync>> {
        assert_eq!(channel, 3);
        if self.fail {
            Err("synthetic voice query failure".into())
        } else {
            Ok(self.playing.then_some(0))
        }
    }
}

#[test]
fn automatic_wait_uses_frame_delta_and_resets_after_manual_or_timed_completion() {
    use cmvs_core::{host::settings::AutoAdvanceSettings, render::message::AutoAdvanceContext};
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    for _ in 0..3 {
        call(&mut code, 0x2153, &[u32::MAX, 0, 0]);
    }
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    pending(&mut vm);
    let audio = AutoVoice {
        playing: false,
        fail: true,
    };
    let settings = AutoAdvanceSettings {
        base: 1,
        ..Default::default()
    };
    let mut input = ActionInput::default();
    input.set_pointer(-1, -1);
    for expected in [Step::Yield, Step::Yield, Step::Continue] {
        assert_eq!(
            messages
                .shared_wait_auto(
                    &mut vm,
                    &mut input,
                    wait_flags(false, true),
                    AutoAdvanceContext {
                        settings,
                        delta_ms: 40,
                        gesture_result: false,
                        read_eligible: true,
                        audio: &audio
                    }
                )
                .unwrap(),
            Some(expected)
        );
    }
    assert_eq!(vm.stack().len_bytes(), 0);
    pending(&mut vm);
    assert_eq!(
        messages
            .shared_wait_auto(
                &mut vm,
                &mut input,
                wait_flags(false, true),
                AutoAdvanceContext {
                    settings,
                    delta_ms: 80,
                    gesture_result: false,
                    read_eligible: true,
                    audio: &audio
                }
            )
            .unwrap(),
        Some(Step::Yield)
    );
    input.set(0, false, false, true).unwrap();
    assert_eq!(
        messages
            .shared_wait(&mut vm, &mut input, wait_flags(false, true))
            .unwrap(),
        Some(Step::Continue)
    );
    assert!(!input.released(0));
    pending(&mut vm);
    for expected in [Step::Yield, Step::Continue] {
        assert_eq!(
            messages
                .shared_wait_auto(
                    &mut vm,
                    &mut input,
                    wait_flags(false, true),
                    AutoAdvanceContext {
                        settings,
                        delta_ms: 50,
                        gesture_result: false,
                        read_eligible: true,
                        audio: &audio
                    }
                )
                .unwrap(),
            Some(expected)
        );
    }
}

#[test]
fn automatic_wait_restarts_timer_while_voice_plays_and_waits_after_it_ends() {
    use cmvs_core::{host::settings::AutoAdvanceSettings, render::message::AutoAdvanceContext};
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    call(&mut code, 0x2153, &[7, 0, 0]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    pending(&mut vm);
    let settings = AutoAdvanceSettings {
        base: 0,
        voice_wait: 2,
        ..Default::default()
    };
    let mut input = ActionInput::default();
    input.set_pointer(-1, -1);
    for (playing, delta, expected) in [
        (false, 200, Step::Yield),
        (true, 1000, Step::Yield),
        (false, 200, Step::Yield),
        (false, 200, Step::Yield),
        (false, 50, Step::Continue),
    ] {
        let audio = AutoVoice {
            playing,
            fail: false,
        };
        assert_eq!(
            messages
                .shared_wait_auto(
                    &mut vm,
                    &mut input,
                    wait_flags(false, true),
                    AutoAdvanceContext {
                        settings,
                        delta_ms: delta,
                        gesture_result: false,
                        read_eligible: true,
                        audio: &audio
                    }
                )
                .unwrap(),
            Some(expected)
        );
    }
}

#[test]
fn automatic_wait_voice_query_failure_preserves_timer_command_input_and_window() {
    use cmvs_core::{host::settings::AutoAdvanceSettings, render::message::AutoAdvanceContext};
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    call(&mut code, 0x2153, &[3, 0, 0]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    pending(&mut vm);
    let mut input = ActionInput::default();
    input.set_pointer(-1, -1);
    let old_input = input.clone();
    let old_window = messages.window(0).cloned();
    let pc = vm.pc();
    let settings = AutoAdvanceSettings::default();
    assert!(
        messages
            .shared_wait_auto(
                &mut vm,
                &mut input,
                wait_flags(false, true),
                AutoAdvanceContext {
                    settings,
                    delta_ms: 200,
                    gesture_result: false,
                    read_eligible: true,
                    audio: &AutoVoice {
                        playing: false,
                        fail: true
                    }
                }
            )
            .is_err()
    );
    assert_eq!(input, old_input);
    assert_eq!(messages.window(0), old_window.as_ref());
    assert_eq!(vm.pc(), pc);
    assert_eq!(vm.repeat_count(), 0);
    assert_eq!(vm.stack().len_bytes(), 12);
    assert_eq!(
        messages
            .shared_wait_auto(
                &mut vm,
                &mut input,
                wait_flags(false, true),
                AutoAdvanceContext {
                    settings,
                    delta_ms: 50,
                    gesture_result: false,
                    read_eligible: true,
                    audio: &AutoVoice {
                        playing: false,
                        fail: false
                    }
                }
            )
            .unwrap(),
        Some(Step::Yield)
    );
}

#[test]
fn automatic_wait_hidden_window_pauses_timer_and_sync_off_ignores_voice_device() {
    use cmvs_core::{host::settings::AutoAdvanceSettings, render::message::AutoAdvanceContext};
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    call(&mut code, 0x214e, &[1, 0]);
    call(&mut code, 0x214c, &[1, 0]);
    call(&mut code, 0x2153, &[3, 0, 0]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 3);
    pending(&mut vm);
    let mut input = ActionInput::default();
    let settings = AutoAdvanceSettings {
        base: 1,
        sync_voice: false,
        ..Default::default()
    };
    let audio = AutoVoice {
        playing: true,
        fail: true,
    };
    assert_eq!(
        messages
            .shared_wait_auto(
                &mut vm,
                &mut input,
                wait_flags(false, true),
                AutoAdvanceContext {
                    settings,
                    delta_ms: 10000,
                    gesture_result: false,
                    read_eligible: true,
                    audio: &audio
                }
            )
            .unwrap(),
        Some(Step::Yield)
    );
    let mut show = vec![];
    call(&mut show, 0x214c, &[0, 0]);
    let show = self::script(&show);
    let mut other = Machine::new(&show).unwrap();
    run(&mut other, &mut messages, 1);
    for expected in [Step::Yield, Step::Continue] {
        assert_eq!(
            messages
                .shared_wait_auto(
                    &mut vm,
                    &mut input,
                    wait_flags(false, true),
                    AutoAdvanceContext {
                        settings,
                        delta_ms: 50,
                        gesture_result: false,
                        read_eligible: true,
                        audio: &audio
                    }
                )
                .unwrap(),
            Some(expected)
        );
    }
}

#[test]
fn recorded_output_requires_explicit_policy_and_yields_without_duplicating_glyphs() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    call(&mut code, 0x2152, &[0, 123, 0]);
    let script = script_with_text(&code, b"\x82\xa0A\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    let mut input = ActionInput::default();
    run(&mut vm, &mut messages, 1);
    pending(&mut vm);
    let pc = vm.pc();
    let before = messages.text(7).cloned();
    assert_eq!(
        messages
            .try_record_output(&mut vm, &mut input, wait_flags(false, false))
            .unwrap(),
        None
    );
    assert_eq!(messages.text(7), before.as_ref());
    assert_eq!(vm.repeat_count(), 0);
    messages.set_record_output(true);
    for i in 1..=3 {
        assert_eq!(
            messages
                .try_record_output(&mut vm, &mut input, wait_flags(false, false))
                .unwrap(),
            Some(Step::Yield)
        );
        assert_eq!(vm.pending_system(), Some((pc, 0x152)));
        assert_eq!(vm.repeat_count(), i);
        assert_eq!(vm.stack().len_bytes(), 12);
        assert_eq!(messages.text(7).unwrap().glyphs.len(), 2);
        assert_eq!(messages.text(7).unwrap().cursor, [40, 0]);
    }
    let glyphs = &messages.text(7).unwrap().glyphs;
    assert_eq!((glyphs[0].code, glyphs[0].position), (0x82a0, [0, 0]));
    assert_eq!(
        (glyphs[1].code, glyphs[1].position, glyphs[1].delay_ms),
        (65, [27, 0], 40)
    );
    messages.advance_frame(40);
    let glyphs = &messages.text(7).unwrap().glyphs;
    assert_eq!((glyphs[0].shown, glyphs[0].opacity), (true, 29));
    assert!(!glyphs[1].shown);
    messages.advance_frame(350);
    assert!(
        messages
            .text(7)
            .unwrap()
            .glyphs
            .iter()
            .all(|g| !g.active && g.shown && g.opacity == 255)
    );
    assert_eq!(
        messages
            .try_record_output(&mut vm, &mut input, wait_flags(false, false))
            .unwrap(),
        Some(Step::Yield)
    );
    assert_eq!(vm.pc(), pc + 2);
    assert_eq!(vm.pending_system(), None);
    assert_eq!(vm.repeat_count(), 0);
    assert_eq!(vm.stack().len_bytes(), 0);
}

#[test]
fn recorded_output_captures_styles_and_ruby_reserved_height_then_clears() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    call(&mut code, 0x2114, &[1, 7]);
    call(&mut code, 0x2117, &[1, 7]);
    call(&mut code, 0x2149, &[2, 0]);
    call(&mut code, 0x2146, &[0xabcdef, 0x123456, 0]);
    call(&mut code, 0x2155, &[0x272727, 0]);
    call(&mut code, 0x2152, &[0, u32::MAX, 0]);
    call(&mut code, 0x214a, &[0]);
    let script = script_with_text(&code, b"A\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 6);
    messages.set_record_output(true);
    pending(&mut vm);
    vm.state_mut().set_system_integer(0, 42).unwrap();
    messages
        .try_record_output(
            &mut vm,
            &mut ActionInput::default(),
            wait_flags(true, false),
        )
        .unwrap();
    let glyph = &messages.text(7).unwrap().glyphs[0];
    assert_eq!(glyph.position, [0, 12]);
    assert_eq!(glyph.colors, [0x123456, 0xabcdef]);
    assert_eq!(glyph.gradient, 2);
    assert_eq!(glyph.outline, [1, 0x272727]);
    assert!(!glyph.active);
    assert_eq!(vm.state().system_integer(0), Some(42));
    run(&mut vm, &mut messages, 1);
    assert!(messages.text(7).unwrap().glyphs.is_empty());
    assert_eq!(messages.text(7).unwrap().cursor, [0, 0]);
}

#[test]
fn configured_text_reveal_modes_durations_and_outline_only_affect_new_glyphs() {
    use cmvs_core::host::settings::TextOutputSettings;
    for mode in 0..=2 {
        for (index, duration) in [50, 200, 350, 500, 650].into_iter().enumerate() {
            let mut code = vec![];
            create(&mut code, 0, 7, [0, 0, 300, 100]);
            call(&mut code, 0x2152, &[0, u32::MAX, 0]);
            call(&mut code, 0x2159, &[0, 0, 0, 0]);
            let script = script_with_text(&code, b"\x82\xa0\x82\xa2\0");
            let mut vm = Machine::new(&script).unwrap();
            let mut messages = MessageHost::default();
            run(&mut vm, &mut messages, 1);
            messages.set_record_output(true);
            messages.set_text_settings(TextOutputSettings {
                bold: false,
                revision_alpha: false,
                speed: 3,
                outline: 2,
                reveal_mode: mode,
                reveal_duration: index as u32,
            });
            pending(&mut vm);
            let mut input = ActionInput::default();
            messages
                .try_record_output(&mut vm, &mut input, wait_flags(false, false))
                .unwrap();
            let first = &messages.text(7).unwrap().glyphs;
            assert_eq!(first[1].delay_ms, 30);
            assert_eq!(first[0].outline[0], 2);
            assert_eq!(first[0].duration_ms, duration);
            // Changing the current settings must not re-time existing glyphs.
            messages.set_text_settings(TextOutputSettings {
                bold: false,
                revision_alpha: false,
                speed: 10,
                outline: 0,
                reveal_mode: 0,
                reveal_duration: 0,
            });
            messages.advance_frame(25);
            let first = &messages.text(7).unwrap().glyphs;
            assert!(first[0].shown && !first[1].shown);
            assert_eq!(first[0].reveal_mode, mode);
            match mode {
                0 => assert!(!first[0].active && first[0].opacity == 255),
                1 => assert_eq!(first[0].opacity, 255 * 25 / duration),
                _ => {
                    assert_eq!(first[0].reveal_width, 31 * 25 / duration);
                    assert_eq!(first[0].opacity, 255);
                }
            }
            messages.advance_frame(1000);
            messages
                .try_record_output(&mut vm, &mut input, wait_flags(false, false))
                .unwrap();
            pending(&mut vm);
            messages
                .try_record_poll(&mut vm, wait_flags(false, false))
                .unwrap();
            let all = &messages.text(7).unwrap().glyphs;
            assert_eq!(all.len(), 4);
            assert_eq!(all[0].outline[0], 2);
            assert_eq!(all[2].outline[0], 0);
            assert_eq!(all[3].delay_ms, 100);
            assert_eq!(all[2].duration_ms, 50);
            messages.advance_frame(0);
            assert!(messages.text(7).unwrap().glyphs[2].shown);
            assert!(!messages.text(7).unwrap().glyphs[3].shown);
        }
    }
}

#[test]
fn bold_updates_default_text_fonts_but_preserves_uploaded_glyphs_and_named_fonts() {
    use cmvs_core::host::settings::TextOutputSettings;
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 300, 100]);
    call(&mut code, 0x2159, &[0, 0, 0, 0]);
    call(&mut code, 0x2159, &[0, 0, 0, 0]);
    call(&mut code, 0x2106, &[0x8000_0000, 7]);
    call(&mut code, 0x2159, &[0, 0, 0, 0]);
    let script = script_with_text(&code, b"\x82\xa0\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    messages.set_record_output(true);
    run(&mut vm, &mut messages, 1);
    for bold in [false, true] {
        messages.set_text_settings(TextOutputSettings {
            bold,
            revision_alpha: bold,
            speed: 0,
            ..Default::default()
        });
        pending(&mut vm);
        messages
            .try_record_poll(&mut vm, wait_flags(false, false))
            .unwrap();
    }
    let glyphs = &messages.text(7).unwrap().glyphs;
    assert_eq!(
        glyphs.iter().map(|g| g.bold).collect::<Vec<_>>(),
        [false, true]
    );
    assert_eq!(
        glyphs.iter().map(|g| g.revision_alpha).collect::<Vec<_>>(),
        [false, true]
    );
    // Set a named face via the bank; it retains its weight through global changes.
    vm.state_mut()
        .set_string(0, cmvs_core::host::settings::DEFAULT_FONT_FACE)
        .unwrap();
    run(&mut vm, &mut messages, 1);
    messages.set_text_settings(TextOutputSettings {
        bold: false,
        revision_alpha: false,
        speed: 0,
        ..Default::default()
    });
    assert!(messages.text(7).unwrap().bold);
    pending(&mut vm);
    messages
        .try_record_poll(&mut vm, wait_flags(false, false))
        .unwrap();
    assert!(messages.text(7).unwrap().glyphs[2].bold);
    assert!(!messages.text(7).unwrap().glyphs[2].revision_alpha);
}

#[test]
fn zero_text_speed_keeps_glyphs_instant_even_with_a_reveal_effect() {
    use cmvs_core::host::settings::TextOutputSettings;
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 300, 100]);
    call(&mut code, 0x2152, &[0, u32::MAX, 0]);
    let script = script_with_text(&code, b"\x82\xa0\x82\xa2\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    messages.set_record_output(true);
    messages.set_text_settings(TextOutputSettings {
        speed: 0,
        reveal_mode: 2,
        ..Default::default()
    });
    pending(&mut vm);
    messages
        .try_record_output(
            &mut vm,
            &mut ActionInput::default(),
            wait_flags(false, false),
        )
        .unwrap();
    assert!(
        messages
            .text(7)
            .unwrap()
            .glyphs
            .iter()
            .all(|g| g.shown && !g.active && g.reveal_width == 31)
    );
}

#[test]
fn recorded_output_click_finishes_and_consumes_only_action_zero_edges() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    call(&mut code, 0x2152, &[0, 0, 0]);
    let script = script_with_text(&code, b"AB\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    messages.set_record_output(true);
    pending(&mut vm);
    let mut input = ActionInput::default();
    input.set(0, true, true, true).unwrap();
    input.set(1, true, true, true).unwrap();
    messages
        .try_record_output(&mut vm, &mut input, wait_flags(false, false))
        .unwrap();
    assert!(
        messages
            .text(7)
            .unwrap()
            .glyphs
            .iter()
            .all(|g| !g.active && g.opacity == 255)
    );
    assert!(input.held(0));
    assert!(!input.pressed(0) && !input.released(0));
    assert!(input.pressed(1) && input.released(1));
    assert_eq!(vm.pending_system(), None);
}

#[test]
fn recorded_output_action_twenty_release_finishes_and_consumes_both_actions() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    call(&mut code, 0x2152, &[0, 0, 0]);
    let script = script_with_text(&code, b"AB\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    messages.set_record_output(true);
    pending(&mut vm);
    let mut input = ActionInput::default();
    input.set(0, true, true, false).unwrap();
    input.set(20, true, true, true).unwrap();
    input.set(1, true, true, true).unwrap();
    messages
        .try_record_output(&mut vm, &mut input, wait_flags(false, false))
        .unwrap();
    assert_eq!(vm.pending_system(), None);
    assert!(messages.text(7).unwrap().glyphs.iter().all(|g| !g.active));
    assert!(input.held(0) && !input.pressed(0));
    assert!(input.held(20) && !input.pressed(20) && !input.released(20));
    assert!(input.pressed(1) && input.released(1));
}

#[test]
fn recorded_output_bypass_keeps_reveal_timing_and_finishes_without_consuming() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    call(&mut code, 0x214e, &[1, 0]);
    call(&mut code, 0x214c, &[1, 0]);
    call(&mut code, 0x2152, &[0, 0, 0]);
    let script = script_with_text(&code, b"AB\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 3);
    messages.set_record_output(true);
    pending(&mut vm);
    let pc = vm.pc();
    let flags = message_flags(false, false, true);
    let mut input = ActionInput::default();
    input.set(0, false, false, true).unwrap();
    let old = input.clone();
    // Hidden: glyphs are laid out with the normal interval, unlike the +1520 skip flag.
    messages
        .try_record_output(&mut vm, &mut input, flags)
        .unwrap();
    assert_eq!(vm.pending_system(), Some((pc, 0x152)));
    let glyphs = &messages.text(7).unwrap().glyphs;
    assert_eq!(
        glyphs.iter().map(|g| g.delay_ms).collect::<Vec<_>>(),
        [0, 40]
    );
    assert!(glyphs.iter().all(|g| g.active));
    let mut code = vec![];
    call(&mut code, 0x214c, &[0, 0]);
    let other_script = script_with_text(&code, b"");
    let mut other_vm = Machine::new(&other_script).unwrap();
    run(&mut other_vm, &mut messages, 1);
    messages
        .try_record_output(&mut vm, &mut input, flags)
        .unwrap();
    assert_eq!(vm.pending_system(), None);
    assert_eq!(vm.pc(), pc + 2);
    assert!(
        messages
            .text(7)
            .unwrap()
            .glyphs
            .iter()
            .all(|g| !g.active && g.opacity == 255)
    );
    assert_eq!(input, old);
}

#[test]
fn recorded_output_hidden_window_keeps_waiting_even_when_skip_finishes_layout() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    call(&mut code, 0x214e, &[1, 0]);
    call(&mut code, 0x214c, &[1, 0]);
    call(&mut code, 0x2152, &[0, 0, 0]);
    let script = script_with_text(&code, b"A\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 3);
    messages.set_record_output(true);
    pending(&mut vm);
    let pc = vm.pc();
    let mut input = ActionInput::default();
    messages
        .try_record_output(&mut vm, &mut input, wait_flags(true, false))
        .unwrap();
    assert_eq!(vm.pending_system(), Some((pc, 0x152)));
    assert_eq!(messages.text(7).unwrap().glyphs.len(), 1);
    let mut code = vec![];
    call(&mut code, 0x214c, &[0, 0]);
    let other_script = script_with_text(&code, b"");
    let mut other_vm = Machine::new(&other_script).unwrap();
    run(&mut other_vm, &mut messages, 1);
    messages
        .try_record_output(&mut vm, &mut input, wait_flags(true, false))
        .unwrap();
    assert_eq!(vm.pending_system(), None);
    assert_eq!(messages.text(7).unwrap().glyphs.len(), 1);
}

/// Records `data[offset..]` in window 0 / text 7 with a 40-wide area and 10-pixel glyphs
/// (line end 30); `setup` runs between the size command and the output.
fn wrapped(setup: &[(u16, Vec<u32>)], data: &[u8], offset: u32) -> MessageHost {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 40, 100]);
    call(&mut code, 0x2143, &[10, 0]);
    for (command, words) in setup {
        call(&mut code, *command, words);
    }
    call(&mut code, 0x2152, &[offset, 0, 0]);
    let script = script_with_text(&code, data);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 2 + setup.len());
    messages.set_record_output(true);
    pending(&mut vm);
    messages
        .try_record_output(
            &mut vm,
            &mut ActionInput::default(),
            wait_flags(false, false),
        )
        .unwrap();
    assert_eq!(vm.pending_system().map(|p| p.1), Some(0x152));
    messages
}
fn positions(messages: &MessageHost) -> Vec<[i32; 2]> {
    let glyphs = &messages.text(7).unwrap().glyphs;
    glyphs.iter().map(|glyph| glyph.position).collect()
}

#[test]
fn recorded_newlines_move_the_pen_without_glyphs_or_reveal_intervals() {
    let messages = wrapped(&[], b"\\nA\\n\\n\x83\x5cB\\n\0", 0);
    // 0x835c is one double-byte character whose trailing byte is a backslash.
    assert_eq!(positions(&messages), [[0, 10], [0, 30], [10, 30]]);
    let text = messages.text(7).unwrap();
    assert_eq!(text.cursor, [0, 40]);
    assert_eq!(
        text.glyphs
            .iter()
            .map(|g| (g.code, g.delay_ms))
            .collect::<Vec<_>>(),
        [(65, 0), (0x835c, 40), (66, 80)]
    );
    let (blank, ok) = ruby_layout(40, &[], b"\\n\\n\0");
    assert!(ok);
    assert!(blank.text(7).unwrap().glyphs.is_empty());
    assert_eq!(blank.text(7).unwrap().cursor, [0, 20]);
}

#[test]
fn recorded_newlines_reserve_ruby_on_the_destination_line_and_clear_break_scratch() {
    let (messages, ok) = ruby_layout(
        200,
        &[(0x2114, vec![1, 7]), (0x2115, vec![4, 7])],
        b"A\\n{\x82\xa0/\x82\xa2}\\nB",
    );
    assert!(ok);
    let glyphs = layout(&messages);
    assert_eq!(
        glyphs.iter().map(|g| (g.0, g.1)).collect::<Vec<_>>(),
        [
            (65, [0, 0]),
            (0x82a0, [0, 14]),
            (0x82a2, [3, 10]),
            (66, [0, 24])
        ]
    );
    assert_eq!(&messages.text(7).unwrap().ruby_lines[..3], &[0, 1, 0]);
    let messages = wrapped(&[(0x2117, vec![1, 7])], b"A\\nB\0", 0);
    assert_eq!(
        positions(&messages),
        [[0, 0], [0, 22]],
        "explicit newline reserves every-line ruby even with ruby disabled"
    );
    // Build up hanging overflow before the newline; a trailing newline clears both words.
    let messages = wrapped(
        &[(0x211e, vec![1, 3, 0, 7])],
        b"\x81\x42\0\x81\x5b\0\x82\xa0\x82\xa0\x82\xa0\x81\x42\\n\0",
        6,
    );
    assert_eq!(messages.text(7).unwrap().layout_scratch, [0, 0]);
    assert_eq!(messages.text(7).unwrap().cursor, [0, 10]);
}

#[test]
fn recorded_newline_overflow_and_unsupported_escapes_are_transactional() {
    // Ruby-line overflow, escapes that never advance and `\w` without a selector.
    for bytes in [
        [b"\\n".repeat(32), vec![0]].concat(),
        b"A\\nB\\x\0".to_vec(),
        b"A\\nB\\w\0".to_vec(),
        b"A\\nB\\\0".to_vec(),
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 100, 100]);
        call(&mut code, 0x2114, &[1, 7]);
        call(&mut code, 0x2152, &[0, 0, 0]);
        let program = script_with_text(&code, &bytes);
        let mut vm = Machine::new(&program).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 2);
        messages.set_record_output(true);
        pending(&mut vm);
        let old = messages.text(7).unwrap().clone();
        let pending_command = vm.pending_system();
        let mut input = ActionInput::default();
        input.set(0, true, true, false).unwrap();
        let before_input = input.clone();
        for _ in 0..2 {
            assert!(
                messages
                    .try_record_output(&mut vm, &mut input, wait_flags(false, false))
                    .is_err()
            );
            assert_eq!(messages.text(7), Some(&old));
            assert_eq!(vm.pending_system(), pending_command);
            assert_eq!(vm.stack().len_bytes(), 12);
            assert_eq!(vm.repeat_count(), 0);
            assert_eq!(input, before_input);
        }
    }
}

#[test]
fn recorded_output_wraps_without_rules_keeping_closing_punctuation_on_the_line() {
    // あああ。 fit with 。 past the line end; the next あ and the half-width e wrap.
    let data = b"\x82\xa0\x82\xa0\x82\xa0\x81\x42\x82\xa0abcde\0";
    let plain = wrapped(&[], data, 0);
    let rows = [0, 0, 0, 0, 10, 10, 10, 10, 10, 20];
    let xs = [0, 10, 20, 30, 0, 10, 15, 20, 25, 0];
    let expected: Vec<_> = xs.iter().zip(rows).map(|(&x, y)| [x, y]).collect();
    assert_eq!(positions(&plain), expected);
    let text = plain.text(7).unwrap();
    assert_eq!(text.cursor, [5, 20]);
    assert_eq!(text.layout_scratch, [0, 0]);
    // Reveal delays keep accumulating across lines.
    let delays: Vec<_> = text.glyphs.iter().map(|glyph| glyph.delay_ms).collect();
    assert_eq!(delays, (0..10).map(|n| 40 * n).collect::<Vec<_>>());
    // Every-line ruby reserves its height above the first and each wrapped line.
    let ruby = wrapped(&[(0x2114, vec![1, 7]), (0x2117, vec![1, 7])], data, 0);
    let shifted: Vec<_> = expected
        .iter()
        .map(|&[x, y]| [x, 12 + y / 10 * 22])
        .collect();
    assert_eq!(positions(&ruby), shifted);
    assert!(
        ruby.text(7)
            .unwrap()
            .ruby_lines
            .iter()
            .all(|&flag| flag == 0)
    );
}

#[test]
fn recorded_output_wraps_with_rules_through_hanging_and_inseparable_limits() {
    // Hanging set 。 at offset 0, inseparable set ー at offset 3, message at offset 6.
    let mut data = b"\x81\x42\0\x81\x5b\0".to_vec();
    for code in [
        0x82a0u16, 0x82a0, 0x82a0, 0x8142, 0x8142, 0x82a0, 0x815b, 0x815b, 0x82a0, 0x82a0, 0x82a0,
        0x815b,
    ] {
        data.extend(code.to_be_bytes());
    }
    data.push(0);
    let messages = wrapped(&[(0x211e, vec![1, 3, 0, 7])], &data, 6);
    assert_eq!(
        positions(&messages),
        [
            // One hanging 。 overflows; the second exceeds the limit of 1 and wraps.
            [0, 0],
            [10, 0],
            [20, 0],
            [30, 0],
            [0, 10],
            [10, 10],
            // A repeated ー overflows once, then あ wraps.
            [20, 10],
            [30, 10],
            [0, 20],
            [10, 20],
            [20, 20],
            // ー after a different character wraps without counting.
            [0, 30],
        ]
    );
    let text = messages.text(7).unwrap();
    assert_eq!(text.cursor, [10, 30]);
    assert_eq!(text.layout_scratch, [0, 0]);
}

/// Records `text` in window 0 / text 7 (area width `width`, 10-pixel glyphs, 40 ms
/// interval) after `setup`; returns whether the output succeeded.
fn ruby_layout(width: u32, setup: &[(u16, Vec<u32>)], text: &[u8]) -> (MessageHost, bool) {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, width, 100]);
    call(&mut code, 0x2143, &[10, 0]);
    for (command, words) in setup {
        call(&mut code, *command, words);
    }
    call(&mut code, 0x2152, &[0, 0, 0]);
    let mut data = text.to_vec();
    data.push(0);
    let script = script_with_text(&code, &data);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 2 + setup.len());
    messages.set_record_output(true);
    pending(&mut vm);
    let ok = messages
        .try_record_output(
            &mut vm,
            &mut ActionInput::default(),
            wait_flags(false, false),
        )
        .is_ok();
    (messages, ok)
}
/// (code, position, size, delay) of every recorded glyph.
fn layout(messages: &MessageHost) -> Vec<(u16, [i32; 2], u32, u32)> {
    let glyphs = &messages.text(7).unwrap().glyphs;
    glyphs
        .iter()
        .map(|g| (g.code, g.position, g.size, g.delay_ms))
        .collect()
}

#[test]
fn recorded_output_spreads_narrow_ruby_and_re_times_the_last_glyph_per_iteration() {
    // あ{いう/えa}お with ruby size 4 and ruby spacing 3.
    let text = b"\x82\xa0{\x82\xa2\x82\xa4/\x82\xa6a}\x82\xa8";
    let setup = [
        (0x2114, vec![1, 7]),
        (0x2115, vec![4, 7]),
        (0x2116, vec![3, 7]),
    ];
    let (messages, ok) = ruby_layout(200, &setup, text);
    assert!(ok);
    // Line 0 holds a group, so the pen drops by the ruby size first. The annotation starts
    // at base start + gap / 2 = 10 + 8 (22.10: 10240 + 8192). The `/` re-times う to 120
    // and adds an interval; え starts at the group delay 40, then `a` and `}` re-time it.
    assert_eq!(
        layout(&messages),
        [
            (0x82a0, [0, 4], 10, 0),
            (0x82a2, [10, 4], 10, 40),
            (0x82a4, [20, 4], 10, 120),
            (0x82a6, [18, 0], 4, 120),
            (0x82a8, [30, 4], 10, 160),
        ]
    );
    let text_object = messages.text(7).unwrap();
    assert_eq!(text_object.cursor, [40, 4]);
    assert_eq!(text_object.ruby_lines[..2], [1, 0]);
    // Without ruby the annotation is skipped and nothing reserves its height.
    let (messages, ok) = ruby_layout(200, &[(0x2117, vec![1, 7])], text);
    assert!(ok);
    assert_eq!(
        layout(&messages),
        [
            (0x82a0, [0, 0], 10, 0),
            (0x82a2, [10, 0], 10, 40),
            (0x82a4, [20, 0], 10, 120),
            (0x82a8, [30, 0], 10, 160),
        ]
    );
    assert!(
        messages
            .text(7)
            .unwrap()
            .ruby_lines
            .iter()
            .all(|&flag| flag == 0)
    );
}

#[test]
fn recorded_output_centres_wide_ruby_and_wraps_groups_as_a_whole() {
    // ああ{あ/いうえ} with the default ruby size 12 on every line: centred at 20 + 10/2
    // − 36/2 = 7, stepping by the ruby size without spacing.
    let (messages, ok) = ruby_layout(
        200,
        &[(0x2114, vec![1, 7]), (0x2117, vec![1, 7])],
        b"\x82\xa0\x82\xa0{\x82\xa0/\x82\xa2\x82\xa4\x82\xa6}",
    );
    assert!(ok);
    let positions: Vec<_> = layout(&messages).iter().map(|g| (g.1, g.2)).collect();
    assert_eq!(
        positions,
        [
            ([0, 12], 10),
            ([10, 12], 10),
            ([20, 12], 10),
            ([7, 0], 12),
            ([19, 0], 12),
            ([31, 0], 12),
        ]
    );
    // Line end 20: the group wraps as one unit onto line 1, which 0x14005b360 marked, so the
    // new line reserves the ruby height; the base then runs past the line end.
    let (messages, ok) = ruby_layout(
        30,
        &[(0x2114, vec![1, 7]), (0x2115, vec![4, 7])],
        b"\x82\xa0\x82\xa0{\x82\xa2\x82\xa4/\x82\xa6}",
    );
    assert!(ok);
    let positions: Vec<_> = layout(&messages).iter().map(|g| g.1).collect();
    assert_eq!(positions, [[0, 0], [10, 0], [0, 14], [10, 14], [8, 10]]);
    let text_object = messages.text(7).unwrap();
    assert_eq!(text_object.ruby_lines[..3], [0, 1, 0]);
    assert_eq!(text_object.cursor, [20, 14]);
    // An annotation without double-byte characters divides by zero in the original.
    let (messages, ok) = ruby_layout(200, &[(0x2114, vec![1, 7])], b"{\x82\xa0/a}");
    assert!(!ok);
    assert!(messages.text(7).unwrap().glyphs.is_empty());
}

#[test]
fn recorded_output_rejects_unsupported_layout_without_partial_glyphs_or_stack_changes() {
    // Wrapping two characters per line reaches line 32, past the ruby-line flags; a group
    // closing its base before any glyph re-times an uninitialized pointer.
    for bytes in [
        &b"A\\q"[..],
        &b"{/ruby}"[..],
        &b"A{base"[..],
        &b"A{\x82\xa0/\x82"[..],
        &b"A\x81"[..],
        &[b'a'; 80][..],
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 50, 100]);
        call(&mut code, 0x2152, &[0, 0, 0]);
        let mut data = bytes.to_vec();
        data.push(0);
        let script = script_with_text(&code, &data);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        messages.set_record_output(true);
        pending(&mut vm);
        let pc = vm.pc();
        let before = messages.text(7).cloned();
        let mut input = ActionInput::default();
        input.set(0, true, true, false).unwrap();
        for _ in 0..2 {
            assert!(
                messages
                    .try_record_output(&mut vm, &mut input, wait_flags(false, false))
                    .is_err()
            );
            assert_eq!(vm.pending_system(), Some((pc, 0x152)));
            assert_eq!(vm.stack().len_bytes(), 12);
            assert_eq!(vm.repeat_count(), 0);
            assert_eq!(messages.text(7), before.as_ref());
            assert!(input.pressed(0));
        }
    }
}

#[test]
fn recorded_output_rejects_missing_windows_bad_references_and_short_arguments() {
    for words in [
        vec![0, 0, 8],
        vec![0, 0, u32::MAX],
        vec![0, 0, 1],
        vec![100, 0, 0],
        vec![0, 0],
        vec![0],
        vec![],
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 100, 100]);
        call(&mut code, 0x2152, &words);
        let script = script_with_text(&code, b"A\0");
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        messages.set_record_output(true);
        pending(&mut vm);
        let before = messages.text(7).cloned();
        let command = vm.pending_system();
        assert!(
            messages
                .try_record_output(
                    &mut vm,
                    &mut ActionInput::default(),
                    wait_flags(false, false)
                )
                .is_err()
        );
        assert_eq!(messages.text(7), before.as_ref());
        assert_eq!(vm.pending_system(), command);
        assert_eq!(vm.stack().len_bytes(), 4 * words.len());
    }
}

#[test]
fn basic_text_layout_counts_reset_on_wrap_and_preserve_text_and_unrelated_results() {
    for (bytes, expected) in [
        (&b""[..], [1, 0, 0]),
        (&b"abcde"[..], [2, 4, 1]),
        (&b"\x82\xa0\x82\xa2\x82\xa4"[..], [2, 4, 2]),
        (&b"\x82\xa0\x82\xa2\x81\x41"[..], [1, 6, 6]),
        (&b"\x82\xa0\x82\xa2{\x82\xa4\x82\xa6/x}"[..], [2, 4, 4]),
        (&b"{ascii/ruby}"[..], [1, 0, 0]),
        (&b"ab\\nc"[..], [2, 2, 1]),
        (&b"a\\cb\\tc\\wxd"[..], [1, 4, 4]),
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 30, 100]);
        call(&mut code, 0x2143, &[10, 0]);
        call(&mut code, 0x2112, &[0, 7]);
        let mut data = bytes.to_vec();
        data.push(0);
        let script = script_with_text(&code, &data);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 2);
        let before = messages.text(7).cloned();
        for i in 0..7 {
            vm.state_mut().set_system_integer(i, 99).unwrap();
        }
        run(&mut vm, &mut messages, 1);
        assert_eq!(messages.text(7), before.as_ref());
        assert_eq!(
            [0, 1, 4].map(|i| vm.state().system_integer(i).unwrap()),
            expected,
            "{bytes:?}"
        );
        for i in [2, 3, 5, 6] {
            assert_eq!(vm.state().system_integer(i), Some(99));
        }
        assert_eq!(vm.stack().len_bytes(), 0);
    }
}

#[test]
fn basic_layout_errors_are_retryable_and_bound_the_callers_sixteen_ruby_flags() {
    let mut overflow = b"\\n".repeat(16);
    overflow.extend(b"{a/b}");
    for bytes in [
        b"\\q".to_vec(),
        b"\\w".to_vec(),
        vec![0x81],
        b"{a/b".to_vec(),
        overflow,
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 100, 100]);
        call(&mut code, 0x2112, &[0, 7]);
        let mut data = bytes.clone();
        data.push(0);
        let script = script_with_text(&code, &data);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        pending(&mut vm);
        let before = messages.text(7).cloned();
        let pc = vm.pc();
        for i in 0..7 {
            vm.state_mut().set_system_integer(i, 99).unwrap();
        }
        for _ in 0..2 {
            assert!(messages.shared_message(&mut vm).is_err(), "{bytes:?}");
            assert_eq!(messages.text(7), before.as_ref());
            assert_eq!(vm.pending_system(), Some((pc, 0x112)));
            assert_eq!(vm.stack().len_bytes(), 8);
            for i in 0..7 {
                assert_eq!(vm.state().system_integer(i), Some(99));
            }
        }
    }
    for words in [
        vec![0, 12],
        vec![0, u32::MAX],
        vec![0, 2],
        vec![100, 7],
        vec![7],
        vec![],
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 100, 100]);
        call(&mut code, 0x2112, &words);
        let script = script_with_text(&code, b"x\0");
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        pending(&mut vm);
        let before = messages.text(7).cloned();
        let pc = vm.pc();
        assert!(messages.shared_message(&mut vm).is_err());
        assert_eq!(messages.text(7), before.as_ref());
        assert_eq!(vm.pending_system(), Some((pc, 0x112)));
        assert_eq!(vm.stack().len_bytes(), 4 * words.len());
    }
}

#[test]
fn basic_layout_string_bank_keeps_lower_stack_and_only_ruby_writes_need_flags() {
    for (bytes, lines) in [
        (b"\\n".repeat(32), 33),
        ([b"\\n".repeat(15), b"{a/b}".to_vec()].concat(), 16),
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 100, 100]);
        code.extend(0x440u16.to_le_bytes());
        code.extend(4u16.to_le_bytes());
        code.extend(123u32.to_le_bytes());
        call(&mut code, 0x2112, &[0x80000003, 7]);
        let script = script_with_text(&code, b"\0");
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        vm.state_mut().set_string(3, &bytes).unwrap();
        run(&mut vm, &mut messages, 2);
        assert_eq!(
            [0, 1, 4].map(|i| vm.state().system_integer(i).unwrap()),
            [lines, 0, 0]
        );
        assert_eq!(vm.stack().len_bytes(), 4);
        assert_eq!(vm.stack().peek_u32(4).unwrap(), 123);
    }
}

#[test]
fn text_measurement_counts_bytes_and_controls_without_moving_the_pen() {
    for (bytes, expected) in [
        (&b""[..], [0, 1, 0]),
        (&b"abcd"[..], [4, 1, 4]),
        (&b"\x82\xa0\x82\xa2AB"[..], [6, 1, 6]),
        (&b"abcd\\nx"[..], [4, 2, 1]),
        (&b"a\\cb\\tc\\wxd"[..], [4, 1, 4]),
        (&b"{\x82\xa0\x82\xa2/\x82\xa4}"[..], [4, 1, 4]),
        (&b"{ascii/ruby}"[..], [0, 1, 0]),
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [20, 540, 1280, 180]);
        call(&mut code, 0x214f, &[3, 5, 0]);
        call(&mut code, 0x211f, &[0, 7]);
        let mut data = bytes.to_vec();
        data.push(0);
        let script = script_with_text(&code, &data);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 2);
        let before = messages.text(7).cloned();
        for i in 0..7 {
            vm.state_mut().set_system_integer(i, 99).unwrap();
        }
        run(&mut vm, &mut messages, 1);
        assert_eq!(messages.text(7), before.as_ref());
        for (slot, value) in [
            (0, 1),
            (1, expected[0]),
            (2, expected[1]),
            (4, expected[2]),
            (3, 99),
            (5, 99),
            (6, 99),
        ] {
            assert_eq!(
                vm.state().system_integer(slot),
                Some(value),
                "{bytes:?} slot {slot}"
            );
        }
        assert_eq!(vm.stack().len_bytes(), 0);
    }
}

#[test]
fn text_measurement_wrap_counts_follow_the_original_default_and_configured_branches() {
    for (bytes, rules, expected) in [
        (&b"abcde"[..], false, [5, 2, 5]),
        (&b"abcde"[..], true, [4, 2, 1]),
        (&b"\x82\xa0\x82\xa2\x82\xa4"[..], false, [6, 2, 6]),
        (&b"\x82\xa0\x82\xa2\x82\xa4"[..], true, [4, 2, 2]),
        (&b"{\x82\xa0\x82\xa2/x}\x82\xa4"[..], false, [6, 2, 6]),
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 30, 100]);
        call(&mut code, 0x2143, &[10, 0]);
        if rules {
            call(&mut code, 0x211e, &[0, 0, 0, 7]);
        }
        call(&mut code, 0x211f, &[1, 7]);
        let mut data = vec![0];
        data.extend(bytes);
        data.push(0);
        let script = script_with_text(&code, &data);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 3 + usize::from(rules));
        assert_eq!(
            [1, 2, 4].map(|slot| vm.state().system_integer(slot).unwrap()),
            expected,
            "{bytes:?} rules={rules}"
        );
        assert_eq!(messages.text(7).unwrap().cursor, [0, 0]);
    }
}

#[test]
fn text_measurement_applies_hanging_and_repeated_character_limits() {
    for (hanging, inseparable, bytes, expected, scratch) in [
        (
            &b"\x81\x41"[..],
            &b""[..],
            &b"\x82\xa0\x81\x41"[..],
            [4, 1, 4],
            [1, 0x82a0],
        ),
        (
            &b""[..],
            &b"\x81\x41"[..],
            &b"\x81\x41\x81\x41\x81\x41"[..],
            [4, 2, 2],
            [0, 0],
        ),
        (
            &b""[..],
            &b"\x81\x41"[..],
            &b"\x82\xa0\x81\x41"[..],
            [2, 2, 2],
            [0, 0],
        ),
    ] {
        let mut data = hanging.to_vec();
        data.push(0);
        let second = data.len() as u32;
        data.extend(inseparable);
        data.push(0);
        let input = data.len() as u32;
        data.extend(bytes);
        data.push(0);
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 20, 100]);
        call(&mut code, 0x2143, &[10, 0]);
        call(&mut code, 0x211e, &[1, second, 0, 7]);
        call(&mut code, 0x211f, &[input, 7]);
        call(&mut code, 0x211f, &[input, 7]);
        let script = script_with_text(&code, &data);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 3);
        for _ in 0..2 {
            run(&mut vm, &mut messages, 1);
            assert_eq!(
                [1, 2, 4].map(|slot| vm.state().system_integer(slot).unwrap()),
                expected
            );
            assert_eq!(messages.text(7).unwrap().layout_scratch, scratch);
        }
    }
}

#[test]
fn text_measurement_rejects_malformed_strings_transactionally() {
    for bytes in [
        &b"\\"[..],
        &b"\\q"[..],
        &b"\\w"[..],
        &b"\x81"[..],
        &b"{base"[..],
        &b"{base/ruby"[..],
        &b"{\x81"[..],
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 100, 100]);
        call(&mut code, 0x211f, &[0, 7]);
        let mut data = bytes.to_vec();
        data.push(0);
        let script = script_with_text(&code, &data);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        pending(&mut vm);
        for i in 0..7 {
            vm.state_mut().set_system_integer(i, 99).unwrap();
        }
        let pc = vm.pc();
        let before = messages.text(7).cloned();
        for _ in 0..2 {
            assert!(messages.shared_message(&mut vm).is_err(), "{bytes:?}");
            assert_eq!(messages.text(7), before.as_ref());
            assert_eq!(vm.pending_system(), Some((pc, 0x11f)));
            assert_eq!(vm.stack().len_bytes(), 8);
            for i in 0..7 {
                assert_eq!(vm.state().system_integer(i), Some(99));
            }
        }
    }
}

#[test]
fn text_measurement_rejects_missing_text_bad_references_and_short_stacks() {
    for words in [
        vec![0, 12],
        vec![0, u32::MAX],
        vec![0, 2],
        vec![100, 7],
        vec![7],
        vec![],
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 100, 100]);
        call(&mut code, 0x211f, &words);
        let script = script_with_text(&code, b"text\0");
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        pending(&mut vm);
        let pc = vm.pc();
        let before = messages.text(7).cloned();
        assert!(messages.shared_message(&mut vm).is_err());
        assert_eq!(messages.text(7), before.as_ref());
        assert_eq!(vm.pending_system(), Some((pc, 0x11f)));
        assert_eq!(vm.stack().len_bytes(), 4 * words.len());
    }
}

#[test]
fn text_measurement_resolves_string_bank_and_preserves_stack_below_arguments() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    code.extend(0x440u16.to_le_bytes());
    code.extend(4u16.to_le_bytes());
    code.extend(0x12345678u32.to_le_bytes());
    call(&mut code, 0x211f, &[0x8000_0003, 7]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    vm.state_mut().set_string(3, b"abc").unwrap();
    run(&mut vm, &mut messages, 1);
    assert_eq!(
        [1, 2, 4].map(|slot| vm.state().system_integer(slot).unwrap()),
        [3, 1, 3]
    );
    assert_eq!(vm.stack().len_bytes(), 4);
    assert_eq!(vm.stack().peek_u32(4).unwrap(), 0x12345678);
}

#[test]
fn text_measurement_bounds_automatic_ruby_line_access_but_not_explicit_newlines() {
    for (bytes, success) in [(vec![b'a'; 33], false), (b"\\n".repeat(40), true)] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 10, 100]);
        call(&mut code, 0x2143, &[10, 0]);
        call(&mut code, 0x211f, &[0, 7]);
        let mut data = bytes;
        data.push(0);
        let script = script_with_text(&code, &data);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 2);
        pending(&mut vm);
        let before = messages.text(7).cloned();
        let command = vm.pending_system();
        assert_eq!(messages.shared_message(&mut vm).is_ok(), success);
        assert_eq!(messages.text(7), before.as_ref());
        if success {
            assert_eq!(vm.state().system_integer(2), Some(41));
        } else {
            assert_eq!(vm.pending_system(), command);
            assert_eq!(vm.stack().len_bytes(), 8);
        }
    }
}

#[test]
fn line_break_rules_copy_both_strings_and_the_overflow_limit() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 540, 1280, 180]);
    // Text offsets: 0 = hanging set, 5 = inseparable set.
    call(&mut code, 0x211e, &[3, 5, 0, 7]);
    let script = script_with_text(&code, b"abcd\0xy\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 2);
    assert_eq!(
        messages.text(7).unwrap().line_break,
        Some(LineBreakRules {
            max_overflow: 3,
            hanging: b"abcd".to_vec(),
            inseparable: b"xy".to_vec(),
        })
    );
    assert_eq!(vm.stack().len_bytes(), 0);
}

#[test]
fn text_object_commands_reject_missing_objects_and_long_strings() {
    let long = [b'a'; 64];
    let mut text = long.to_vec();
    text.push(0);
    let mut cases = vec![];
    for (command, words) in [
        (0x2115u16, vec![15, 6]),
        (0x2115, vec![15, 12]),
        (0x2115, vec![15, u32::MAX]),
        (0x211e, vec![3, 0, 0, 7]),
        (0x2117, vec![7]),
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 10, 10]);
        call(&mut code, command, &words);
        cases.push(code);
    }
    for code in cases {
        let script = script_with_text(&code, &text);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        pending(&mut vm);
        let (command, bytes) = (vm.pending_system(), vm.stack().len_bytes());
        assert!(messages.shared_message(&mut vm).is_err());
        assert_eq!(vm.pending_system(), command);
        assert_eq!(vm.stack().len_bytes(), bytes);
        assert_eq!(messages.text(7), Some(&created_text([0, 0], [10, 10])));
    }
}

/// Window 0 with child 2 animated by `frames` (next, duration, source x), all 48x48 at y 320.
fn animated(frames: &[(u32, u32, u32)], start: u32) -> Vec<u8> {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 540, 1280, 180]);
    call(&mut code, 0x2178, &[2, 0]);
    call(&mut code, 0x2180, &[2, 0]);
    call(&mut code, 0x21cf, &[2, 0]);
    for (index, &(next, duration, x)) in frames.iter().enumerate() {
        call(
            &mut code,
            0x21d0,
            &[
                u32::MAX,
                0,
                48,
                48,
                320,
                x,
                duration,
                next,
                index as u32,
                2,
                0,
            ],
        );
    }
    call(&mut code, 0x21d1, &[start, 2, 0]);
    code
}
fn child_words(messages: &MessageHost) -> Vec<u32> {
    messages.window(0).unwrap().object.children[&2]
        .draw
        .as_ref()
        .unwrap()
        .snapshot_words()[2..8]
        .to_vec()
}

#[test]
fn playback_starts_at_a_frame_and_advances_by_clamped_frame_time() {
    let frames = [(1, 100, 0), (2, 100, 48), (0, 100, 96)];
    let script = script(&animated(&frames, 1));
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 4 + frames.len() + 1);
    assert_eq!(vm.stack().len_bytes(), 0);
    // Starting copies the frame; the origin (-1) keeps the draw state's value.
    assert_eq!(child_words(&messages), [48, 320, 48, 48, 0, 0]);
    messages.advance_frame(99);
    assert_eq!(child_words(&messages)[0], 48);
    messages.advance_frame(1);
    assert_eq!(child_words(&messages)[0], 96);
    // One 1000 ms frame counts as 200 ms: two steps, looping back to frame 0.
    messages.advance_frame(1000);
    assert_eq!(child_words(&messages)[0], 48);
    let animation = messages.window(0).unwrap().object.children[&2]
        .draw
        .as_ref()
        .unwrap()
        .animation
        .clone()
        .unwrap();
    assert_eq!(
        (
            animation.playing,
            animation.start,
            animation.current,
            animation.elapsed
        ),
        (true, 1, 1, 0)
    );
}

#[test]
fn ended_animations_are_freed_and_minus_two_disposes_the_child() {
    for (end, survives) in [(u32::MAX, true), ((-2i32) as u32, false)] {
        let script = script(&animated(&[(1, 50, 0), (end, 50, 48)], 0));
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 4 + 2 + 1);
        messages.advance_frame(50);
        assert_eq!(child_words(&messages)[0], 48);
        messages.advance_frame(49);
        assert!(
            messages.window(0).unwrap().object.children[&2]
                .draw
                .as_ref()
                .unwrap()
                .animation
                .is_some()
        );
        messages.advance_frame(1);
        let object = &messages.window(0).unwrap().object;
        assert_eq!(object.children.contains_key(&2), survives, "{end}");
        if survives {
            let child = &object.children[&2];
            assert!(child.draw.as_ref().unwrap().animation.is_none());
            assert_eq!(child.draw.as_ref().unwrap().source_rect()[0], 48);
        }
    }
}

#[test]
fn zero_length_loops_stop_after_one_pass_per_frame() {
    // Unwritten frames are zero: frame 0 loops to itself with no duration.
    let script = script(&animated(&[], 0));
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 4 + 1);
    messages.advance_frame(16);
    assert_eq!(child_words(&messages), [0, 0, 0, 0, 0, 0]);
}

#[test]
fn playback_rejects_out_of_table_frames() {
    for code in [animated(&[], 64), {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 540, 1280, 180]);
        call(&mut code, 0x2178, &[2, 0]);
        call(&mut code, 0x2180, &[2, 0]);
        call(&mut code, 0x21cf, &[2, 0]);
        call(&mut code, 0x21d0, &[0, 0, 48, 48, 0, 0, 100, 64, 0, 2, 0]);
        code
    }] {
        let script = script(&code);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 4);
        pending(&mut vm);
        let (command, bytes) = (vm.pending_system(), vm.stack().len_bytes());
        assert!(messages.shared_message(&mut vm).is_err());
        assert_eq!(vm.pending_system(), command);
        assert_eq!(vm.stack().len_bytes(), bytes);
    }
}

#[test]
fn window_opacity_caps_at_255_and_keeps_negative_values() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 540, 1280, 180]);
    call(&mut code, 0x2178, &[6, 0]);
    call(&mut code, 0x2180, &[6, 0]);
    call(&mut code, 0x2186, &[128, 6, 0]);
    call(&mut code, 0x2186, &[300, 6, 0]);
    call(&mut code, 0x2186, &[u32::MAX, 6, 0]);
    call(&mut code, 0x2186, &[1, u32::MAX, 0]);
    let program = script(&code);
    let mut vm = Machine::new(&program).unwrap();
    let mut messages = MessageHost::default();
    let opacity = |messages: &MessageHost| {
        messages.window(0).unwrap().object.children[&6]
            .draw
            .as_ref()
            .unwrap()
            .opacity()
    };
    run(&mut vm, &mut messages, 4);
    assert_eq!(opacity(&messages), 128);
    run(&mut vm, &mut messages, 1);
    assert_eq!(opacity(&messages), 255);
    run(&mut vm, &mut messages, 1);
    assert_eq!(opacity(&messages), u32::MAX);
    // The window object itself has no draw state.
    pending(&mut vm);
    assert!(messages.shared_message(&mut vm).is_err());
    assert_eq!(vm.pending_system().map(|p| p.1), Some(0x186));
}

#[test]
fn switch_state_one_position_and_text_clearing() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 540, 1280, 180]);
    call(&mut code, 0x215a, &[u32::MAX, 40, 0]);
    call(&mut code, 0x2145, &[100, 900, 5, 6, 0]);
    call(&mut code, 0x214f, &[u32::MAX, 12, 0]);
    call(&mut code, 0x214a, &[0]);
    let program = script(&code);
    let mut vm = Machine::new(&program).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 2);
    let window = messages.window(0).unwrap();
    assert_eq!(window.switch_positions, [[0, 540], [40, -1]]);
    assert_eq!(window.position, [0, 540]);
    run(&mut vm, &mut messages, 1);
    let before = messages.text(7).unwrap().clone();
    assert_eq!(before.cursor, [6, 5]);
    run(&mut vm, &mut messages, 1);
    assert_eq!(messages.text(7).unwrap().cursor, [12, -1]);
    run(&mut vm, &mut messages, 1);
    assert_eq!(messages.text(7), Some(&before));
    assert_eq!(vm.stack().len_bytes(), 0);
    for (command, words) in [
        (0x214au16, vec![1]),
        (0x215a, vec![0, 1]),
        (0x215a, vec![0]),
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 10, 10]);
        call(&mut code, command, &words);
        let program = script(&code);
        let mut vm = Machine::new(&program).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        pending(&mut vm);
        let bytes = vm.stack().len_bytes();
        assert!(messages.shared_message(&mut vm).is_err());
        assert_eq!(vm.pending_system().map(|p| p.1), Some(command - 0x2000));
        assert_eq!(vm.stack().len_bytes(), bytes);
    }
}

#[test]
fn window_cursor_is_absolute_signed_unclamped_and_isolated_from_layout() {
    let points = [[12, 34], [u32::MAX, 0x8000_0000], [9000, 8000], [0, 0]];
    let mut code = vec![];
    create(&mut code, 0, 7, [30, 540, 1280, 180]);
    create(&mut code, 1, 2, [50, 60, 100, 20]);
    for [x, y] in points {
        call(&mut code, 0x214f, &[y, x, 0]);
    }
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 2);
    let window = messages.window(0).cloned();
    let other = messages.text(2).cloned();
    let initial = messages.text(7).unwrap().clone();
    vm.state_mut().set_system_integer(0, 91).unwrap();
    for [x, y] in points {
        let mut expected = initial.clone();
        expected.cursor = [x as i32, y as i32];
        pending(&mut vm);
        let pc = vm.pc();
        assert!(messages.shared_message(&mut vm).unwrap());
        assert_eq!(vm.pc(), pc + 2);
        assert_eq!(vm.pending_system(), None);
        assert_eq!(vm.stack().len_bytes(), 0);
        assert_eq!(vm.state().system_integer(0), Some(91));
        assert_eq!(messages.text(7), Some(&expected));
        assert_eq!(messages.window(0), window.as_ref());
        assert_eq!(messages.text(2), other.as_ref());
    }
}

#[test]
fn showing_and_hiding_a_window_toggles_window_text_and_object() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 540, 1280, 180]);
    call(&mut code, 0x2180, &[u32::MAX, 0]);
    call(&mut code, 0x2150, &[600, 30, 0, 0]);
    call(&mut code, 0x214e, &[1, 0]);
    call(&mut code, 0x214e, &[5, 0]);
    call(&mut code, 0x214e, &[0, 0]);
    let program = script(&code);
    let mut vm = Machine::new(&program).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 3);
    assert!(!messages.window(0).unwrap().visible);
    run(&mut vm, &mut messages, 1);
    let window = messages.window(0).unwrap();
    assert!(window.visible && window.object.shown);
    let text = messages.text(7).unwrap();
    // Showing moves the text object to the window position, which it already shares here.
    assert!(text.visible);
    assert_eq!(text.position, [30, 600]);
    // Already shown: nothing changes.
    run(&mut vm, &mut messages, 1);
    assert!(messages.window(0).unwrap().visible);
    run(&mut vm, &mut messages, 1);
    let window = messages.window(0).unwrap();
    assert!(!window.visible && !window.object.shown);
    assert!(!messages.text(7).unwrap().visible);
    assert_eq!(vm.stack().len_bytes(), 0);
    for words in [vec![1, 3], vec![1, 8], vec![1, u32::MAX], vec![0]] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 10, 10]);
        call(&mut code, 0x214e, &words);
        let program = script(&code);
        let mut vm = Machine::new(&program).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        pending(&mut vm);
        let bytes = vm.stack().len_bytes();
        assert!(messages.shared_message(&mut vm).is_err());
        assert_eq!(vm.pending_system().map(|p| p.1), Some(0x14e));
        assert_eq!(vm.stack().len_bytes(), bytes);
    }
}

#[test]
fn window_presence_and_temporary_hiding() {
    let mut code = vec![];
    create(&mut code, 2, 7, [0, 540, 1280, 180]);
    call(&mut code, 0x214b, &[2]);
    call(&mut code, 0x214b, &[3]);
    // Hiding a window that is not shown does nothing.
    call(&mut code, 0x214c, &[1, 2]);
    call(&mut code, 0x214e, &[1, 2]);
    call(&mut code, 0x214c, &[9, 2]);
    call(&mut code, 0x214c, &[0, 2]);
    call(&mut code, 0x214c, &[1, 2]);
    // Hiding the window clears the temporary flag.
    call(&mut code, 0x214e, &[0, 2]);
    // Create a lower slot last, then show both windows.
    create(&mut code, 0, 5, [0, 0, 100, 100]);
    call(&mut code, 0x214e, &[1, 2]);
    call(&mut code, 0x214e, &[1, 0]);
    let program = script(&code);
    let mut vm = Machine::new(&program).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 2);
    assert_eq!(vm.state().system_integer(0), Some(1));
    run(&mut vm, &mut messages, 1);
    assert_eq!(vm.state().system_integer(0), Some(0));
    run(&mut vm, &mut messages, 1);
    assert!(!messages.window(2).unwrap().hidden);
    run(&mut vm, &mut messages, 2);
    let window = messages.window(2).unwrap();
    assert!(window.visible && window.hidden && !window.object.shown);
    assert!(messages.visible_window_objects().next().is_none());
    assert!(!messages.text(7).unwrap().visible);
    run(&mut vm, &mut messages, 1);
    let window = messages.window(2).unwrap();
    assert!(!window.hidden && window.object.shown);
    assert_eq!(
        messages.visible_window_objects().collect::<Vec<_>>(),
        [&window.object]
    );
    assert!(messages.text(7).unwrap().visible);
    run(&mut vm, &mut messages, 2);
    let window = messages.window(2).unwrap();
    assert!(!window.visible && !window.hidden && !window.object.shown);
    assert!(messages.visible_window_objects().next().is_none());
    run(&mut vm, &mut messages, 3);
    assert_eq!(
        messages
            .visible_window_objects()
            .map(std::ptr::from_ref)
            .collect::<Vec<_>>(),
        [0, 2].map(|slot| std::ptr::from_ref(&messages.window(slot).unwrap().object))
    );
    assert_eq!(vm.stack().len_bytes(), 0);
    for (command, words) in [
        (0x214bu16, vec![8]),
        (0x214b, vec![u32::MAX]),
        (0x214c, vec![1, 3]),
        (0x214c, vec![2]),
    ] {
        let mut code = vec![];
        create(&mut code, 2, 7, [0, 0, 10, 10]);
        call(&mut code, command, &words);
        let program = script(&code);
        let mut vm = Machine::new(&program).unwrap();
        vm.state_mut().set_system_integer(0, 9).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        pending(&mut vm);
        let bytes = vm.stack().len_bytes();
        assert!(messages.shared_message(&mut vm).is_err(), "{command:x}");
        assert_eq!(vm.pending_system().map(|p| p.1), Some(command - 0x2000));
        assert_eq!(vm.stack().len_bytes(), bytes);
        assert_eq!(vm.state().system_integer(0), Some(9));
    }
}

#[test]
fn pointer_hit_test_is_relative_to_the_window_and_half_open() {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 540, 1280, 180]);
    // Rectangle (1100, 20) 100x50 inside the window at (0, 540).
    for _ in 0..6 {
        call(&mut code, 0x215f, &[50, 100, 20, 1100, 0]);
    }
    let program = script(&code);
    let mut vm = Machine::new(&program).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    let mut input = ActionInput::default();
    let mut hits = vec![];
    for (x, y) in [
        (1100, 560),
        (1199, 609),
        (1200, 560),
        (1100, 610),
        (1099, 600),
        (-1, -1),
    ] {
        input.set_pointer(x, y);
        pending(&mut vm);
        assert!(!messages.shared_message(&mut vm).unwrap());
        assert!(messages.shared_window_pointer(&mut vm, &input).unwrap());
        hits.push(vm.state().system_integer(0));
    }
    assert_eq!(hits, [Some(1), Some(1), Some(0), Some(0), Some(0), Some(0)]);
    assert_eq!(vm.stack().len_bytes(), 0);
    for words in [vec![0, 0, 0, 0, 1], vec![0, 0, 0, 0, 8], vec![0, 0, 0, 0]] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 10, 10]);
        call(&mut code, 0x215f, &words);
        let program = script(&code);
        let mut vm = Machine::new(&program).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, 1);
        pending(&mut vm);
        let bytes = vm.stack().len_bytes();
        assert!(messages.shared_window_pointer(&mut vm, &input).is_err());
        assert_eq!(vm.pending_system().map(|p| p.1), Some(0x15f));
        assert_eq!(vm.stack().len_bytes(), bytes);
    }
}

#[test]
fn window_scale_snaps_near_one_and_preserves_other_float_bits() {
    let values = [
        0.95f32.to_bits(),
        1.05f32.to_bits(),
        1.0f32.to_bits(),
        0.95f32.to_bits() - 1,
        1.05f32.to_bits() + 1,
        2.0f32.to_bits(),
        (-0.0f32).to_bits(),
        (-2.0f32).to_bits(),
        f32::INFINITY.to_bits(),
        0x7fc01234,
    ];
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 540, 1280, 180]);
    call(&mut code, 0x2180, &[u32::MAX, 0]);
    for raw in values {
        call(&mut code, 0x20ec, &[raw, 0]);
    }
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    vm.state_mut().set_system_integer(0, 11).unwrap();
    run(&mut vm, &mut messages, 2);
    let initial = messages.window(0).unwrap().clone();
    for (i, raw) in values.into_iter().enumerate() {
        run(&mut vm, &mut messages, 1);
        let expected = if i < 3 { 1.0f32.to_bits() } else { raw };
        let mut window = initial.clone();
        window
            .object
            .draw
            .as_mut()
            .unwrap()
            .set_scale_bits([expected, expected]);
        assert_eq!(messages.window(0), Some(&window));
        assert_eq!(messages.text(7).unwrap().scale_bits, expected);
        assert_eq!(vm.state().system_integer(0), Some(11));
        assert_eq!(vm.stack().len_bytes(), 0);
    }
}

#[test]
fn window_object_presence_ignores_images_visibility_and_draw_state_and_tracks_children() {
    let mut code = vec![];
    create(&mut code, 0, 0, [10, 20, 100, 40]);
    code.extend(0x440u16.to_le_bytes());
    code.extend(4u16.to_le_bytes());
    code.extend(0x12345678u32.to_le_bytes());
    let first = [
        (u32::MAX, 1),
        (0x80000000, 1),
        (64, 0),
        (768, 0),
        (65536, 0),
    ];
    for (child, _) in first {
        call(&mut code, 0x217b, &[child, 0]);
    }
    call(&mut code, 0x2178, &[64, 0]);
    call(&mut code, 0x217b, &[64, 0]);
    call(&mut code, 0x2179, &[64, 0]);
    call(&mut code, 0x217b, &[64, 0]);
    let program = script(&code);
    let mut vm = Machine::new(&program).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    vm.state_mut().set_system_integer(1, 99).unwrap();
    let check = |vm: &mut Machine, messages: &mut MessageHost, result| {
        let window = messages.window(0).unwrap().clone();
        let text = messages.text(0).unwrap().clone();
        pending(vm);
        let pc = vm.pc();
        assert!(messages.shared_message(vm).unwrap());
        assert_eq!(vm.pc(), pc + 2);
        assert_eq!(vm.state().system_integer(0), Some(result));
        assert_eq!(vm.state().system_integer(1), Some(99));
        assert_eq!(vm.stack().len_bytes(), 4);
        assert_eq!(vm.stack().peek_u32(4).unwrap(), 0x12345678);
        assert_eq!(messages.window(0), Some(&window));
        assert_eq!(messages.text(0), Some(&text));
    };
    for (_, result) in first {
        check(&mut vm, &mut messages, result);
    }
    run(&mut vm, &mut messages, 1);
    assert!(!messages.window(0).unwrap().object.children[&64].shown);
    check(&mut vm, &mut messages, 1);
    run(&mut vm, &mut messages, 1);
    check(&mut vm, &mut messages, 0);
}

#[test]
fn direct_text_destruction_and_rejected_targets_keep_state_atomic() {
    let mut code = vec![];
    call(&mut code, 0x2100, &[0, 0, 4]);
    call(&mut code, 0x2101, &[4]);
    call(&mut code, 0x2101, &[4]);
    let destroying = script_with_text(&code, b"\0");
    let mut vm = Machine::new(&destroying).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 3);
    assert!(messages.text(4).is_none());
    assert!(messages.font_present(4));
    assert_eq!(vm.stack().len_bytes(), 0);
    // Missing, out-of-range and negative targets, and freeing a window's text object.
    for (command, words, window) in [
        (0x2102u16, vec![0, 0, 4], false),
        (0x2113, vec![1, 12], false),
        (0x2104, vec![u32::MAX], false),
        (0x2101, vec![12], false),
        (0x2101, vec![3], true),
    ] {
        let mut code = vec![];
        if window {
            create(&mut code, 0, 3, [0, 0, 10, 10]);
        }
        call(&mut code, command, &words);
        let script = script(&code);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        run(&mut vm, &mut messages, usize::from(window));
        let before = messages.text(3).cloned();
        pending(&mut vm);
        let bytes = vm.stack().len_bytes();
        assert!(messages.shared_message(&mut vm).is_err(), "{command:x}");
        assert_eq!(vm.pending_system().map(|p| p.1), Some(command - 0x2000));
        assert_eq!(vm.stack().len_bytes(), bytes);
        assert_eq!(messages.text(3).cloned(), before);
    }
}

/// Text object 1 with a 20-pixel glyph, no spacing, area (10, 5, 70, 100), outline mode 0.
fn direct_output(code: &mut Vec<u8>) {
    call(code, 0x2100, &[0, 0, 1]);
    call(code, 0x2103, &[100, 70, 5, 10, 1]);
    call(code, 0x2105, &[0, 0, 20, 1]);
    call(code, 0x2113, &[0, 1]);
}

#[test]
fn direct_half_width_text_uses_backend_ink_extent_with_minimum_half_size_and_wraps() {
    #[derive(Debug)]
    struct Metrics;
    impl cmvs_core::render::message::GlyphMetrics for Metrics {
        fn ink_width(&self, face: &[u8], code: u16, _: u32) -> Result<u32, &'static str> {
            assert_eq!(face, cmvs_core::host::settings::DEFAULT_FONT_FACE);
            match code {
                0x20 => Ok(0),
                0x57 => Ok(17),
                _ => Err("missing synthetic glyph"),
            }
        }
    }
    let mut code = vec![];
    direct_output(&mut code);
    call(&mut code, 0x210b, &[1, 1]);
    let script = script_with_text(&code, b"\0W W W\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    messages.set_record_output(true);
    messages.set_glyph_metrics(Box::new(Metrics));
    run(&mut vm, &mut messages, 5);
    let text = messages.text(1).unwrap();
    assert_eq!(
        text.glyphs.iter().map(|g| g.position).collect::<Vec<_>>(),
        [[10, 5], [27, 5], [37, 5], [54, 5], [10, 25]]
    );
    assert_eq!(text.cursor, [27, 25]);
}

fn font_cell_step(
    vm: &mut Machine,
    messages: &mut MessageHost,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    font_cell_profile_step(vm, messages, "cmvs-20171114")
}
fn font_cell_profile_step(
    vm: &mut Machine,
    messages: &mut MessageHost,
    profile_id: &str,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let profile = cmvs_core::profile::Registry::builtin()
        .profile(profile_id)
        .unwrap();
    let mut input = ActionInput::default();
    let command = vm.pending_system().unwrap().1;
    let mut hosts = cmvs_core::vm::dispatch::Hosts::default();
    if cmvs_core::vm::dispatch::uses_message_state(command) {
        hosts.messages = Some(&mut *messages);
    } else {
        hosts.text = Some(cmvs_core::vm::dispatch::TextHosts {
            messages: &mut *messages,
            input: &mut input,
            flags: Default::default(),
        });
    }
    match cmvs_core::vm::dispatch::run(profile.semantics(command), vm, &mut hosts)? {
        Some(
            cmvs_core::vm::dispatch::Flow::Done
            | cmvs_core::vm::dispatch::Flow::Yield
            | cmvs_core::vm::dispatch::Flow::Wait,
        ) => Ok(true),
        Some(
            cmvs_core::vm::dispatch::Flow::Unhandled | cmvs_core::vm::dispatch::Flow::Unavailable,
        ) => Ok(false),
        Some(
            cmvs_core::vm::dispatch::Flow::Runtime(_)
            | cmvs_core::vm::dispatch::Flow::Control(_)
            | cmvs_core::vm::dispatch::Flow::SystemSave(_)
            | cmvs_core::vm::dispatch::Flow::SystemWritten
            | cmvs_core::vm::dispatch::Flow::Platform(_)
            | cmvs_core::vm::dispatch::Flow::DeviceFramePending,
        ) => {
            unreachable!("text handler returned platform flow")
        }
        None => Ok(messages.shared_message(vm)?),
    }
}
fn run_font_cells(vm: &mut Machine, messages: &mut MessageHost, count: usize) {
    for _ in 0..count {
        pending(vm);
        assert!(font_cell_step(vm, messages).unwrap());
    }
}

#[test]
fn measurement_and_all_main_output_paths_share_proportional_advances() {
    #[derive(Debug)]
    struct Metrics;
    impl cmvs_core::render::message::GlyphMetrics for Metrics {
        fn ink_width(&self, _: &[u8], _: u16, _: u32) -> Result<u32, &'static str> {
            Ok(20)
        }
        fn advance_width(&self, _: &[u8], _: u16, _: u32, _: bool) -> Result<u32, &'static str> {
            Ok(10)
        }
    }
    for (profile, op) in [
        "cmvs-20190305",
        "cmvs-20190405",
        "cmvs-20211006",
        "cmvs-20221105",
    ]
    .into_iter()
    .flat_map(|profile| [0x210b, 0x2152, 0x2154, 0x2157, 0x2159].map(|op| (profile, op)))
    {
        let mut code = vec![];
        create(&mut code, 0, 1, [0, 0, 300, 100]);
        call(&mut code, 0x2103, &[100, 70, 5, 10, 1]);
        call(&mut code, 0x2105, &[0, 0, 20, 1]);
        call(&mut code, 0x23ac, &[1]);
        call(&mut code, 0x211d, &[1, 1]);
        match op {
            0x210b => call(&mut code, op, &[1, 1]),
            0x2154 => call(&mut code, op, &[1, 0]),
            0x2159 => call(&mut code, op, &[0, 1, u32::MAX, 0]),
            _ => call(&mut code, op, &[1, u32::MAX, 0]),
        }
        let program = script_with_text(&code, b"\0\x82\xa0\x82\xa0\x82\xa0\x82\xa0\x82\xa0\0");
        let mut vm = Machine::new(&program).unwrap();
        let mut messages = MessageHost::default();
        messages.set_record_output(true);
        messages.set_glyph_metrics(Box::new(Metrics));
        for _ in 0..5 {
            pending(&mut vm);
            assert!(font_cell_profile_step(&mut vm, &mut messages, profile).unwrap());
        }
        assert_eq!(vm.state().system_integer(2), Some(1));
        assert_eq!(vm.state().system_integer(1), Some(50));
        pending(&mut vm);
        assert!(font_cell_profile_step(&mut vm, &mut messages, profile).unwrap());
        let text = messages.text(1).unwrap();
        assert_eq!(
            text.glyphs.iter().map(|g| g.position).collect::<Vec<_>>(),
            [[10, 5], [20, 5], [30, 5], [40, 5], [50, 5]],
            "{op:x}"
        );
        assert_eq!(text.cursor, [60, 5], "{op:x}");
    }
}

#[test]
fn proportional_output_uses_cell_advance_and_switches_back_without_changing_results() {
    #[derive(Debug)]
    struct Metrics;
    impl cmvs_core::render::message::GlyphMetrics for Metrics {
        fn ink_width(&self, _: &[u8], _: u16, _: u32) -> Result<u32, &'static str> {
            Ok(17)
        }
        fn advance_width(&self, _: &[u8], code: u16, _: u32, _: bool) -> Result<u32, &'static str> {
            Ok(if code == 0x82a0 { 13 } else { 3 })
        }
    }
    let mut code = vec![];
    direct_output(&mut code);
    call(&mut code, 0x23ac, &[u32::MAX]);
    call(&mut code, 0x210b, &[1, 1]);
    call(&mut code, 0x23ac, &[0]);
    call(&mut code, 0x210b, &[1, 1]);
    let script = script_with_text(&code, b"\0W\x82\xa0\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    messages.set_record_output(true);
    messages.set_glyph_metrics(Box::new(Metrics));
    run_font_cells(&mut vm, &mut messages, 4);
    vm.state_mut().set_system_integer(0, 123).unwrap();
    run_font_cells(&mut vm, &mut messages, 4);
    let text = messages.text(1).unwrap();
    assert_eq!(
        text.glyphs.iter().map(|g| g.position).collect::<Vec<_>>(),
        [[10, 5], [13, 5], [26, 5], [43, 5]]
    );
    assert_eq!(text.cursor, [63, 5]);
    assert_eq!(vm.state().system_integer(0), Some(123));
    assert_eq!(vm.stack().len_bytes(), 0);
}

#[test]
fn proportional_output_without_metrics_keeps_pending_stack_and_text() {
    let mut code = vec![];
    direct_output(&mut code);
    call(&mut code, 0x23ac, &[1]);
    call(&mut code, 0x210b, &[1, 1]);
    let script = script_with_text(&code, b"\0\x82\xa0\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    messages.set_record_output(true);
    run_font_cells(&mut vm, &mut messages, 5);
    pending(&mut vm);
    let before = messages.text(1).unwrap().clone();
    let stack = vm.stack().len_bytes();
    assert!(
        font_cell_step(&mut vm, &mut messages)
            .unwrap_err()
            .to_string()
            .contains("font metrics")
    );
    assert_eq!(messages.text(1), Some(&before));
    assert_eq!(vm.stack().len_bytes(), stack);
    assert_eq!(vm.pending_system().map(|p| p.1), Some(0x10b));
}

#[derive(Debug)]
struct RubyAdvances {
    fail: bool,
}
impl cmvs_core::render::message::GlyphMetrics for RubyAdvances {
    fn ink_width(&self, _: &[u8], _: u16, _: u32) -> Result<u32, &'static str> {
        Err("ruby must use cell advance")
    }
    fn advance_width(&self, _: &[u8], code: u16, size: u32, _: bool) -> Result<u32, &'static str> {
        match (size, code) {
            (10, 0x82a0) => Ok(13),
            (10, 0x82a2) => Ok(9),
            (10, 0x82a8) => Ok(7),
            (4, _) if self.fail => Err("synthetic ruby metrics failure"),
            (4, 0x82a4 | 0x8145) => Ok(3),
            (4, 0x82a6) => Ok(5),
            _ => Err("unexpected ruby metrics request"),
        }
    }
}
fn font_cell_ruby_code() -> Vec<u8> {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 200, 100]);
    call(&mut code, 0x2143, &[10, 0]);
    call(&mut code, 0x2114, &[1, 7]);
    call(&mut code, 0x2115, &[4, 7]);
    call(&mut code, 0x2116, &[999, 7]);
    call(&mut code, 0x2105, &[0, 2, 10, 7]);
    call(&mut code, 0x23ac, &[1]);
    call(&mut code, 0x2152, &[0, 0, 0]);
    code
}
fn prepare_font_cell_ruby(vm: &mut Machine, messages: &mut MessageHost, fail: bool) {
    run(vm, messages, 6);
    messages.set_record_output(true);
    messages.set_glyph_metrics(Box::new(RubyAdvances { fail }));
    run_font_cells(vm, messages, 1);
    pending(vm);
}

#[test]
fn proportional_ruby_centres_actual_advances_and_preserves_base_reveal_timing() {
    let script = script_with_text(
        &font_cell_ruby_code(),
        b"{\x82\xa0\x82\xa2/\x82\xa4\x82\xa6}\x82\xa8\0",
    );
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    prepare_font_cell_ruby(&mut vm, &mut messages, false);
    assert!(font_cell_step(&mut vm, &mut messages).unwrap());
    assert_eq!(
        layout(&messages),
        [
            (0x82a0, [0, 4], 10, 0),
            (0x82a2, [15, 4], 10, 80),
            (0x82a4, [9, 0], 4, 0),
            (0x82a6, [12, 0], 4, 80),
            (0x82a8, [26, 4], 10, 120),
        ]
    );
    assert_eq!(messages.text(7).unwrap().cursor, [35, 4]);
    assert_eq!(vm.pending_system().map(|p| p.1), Some(0x152));
    assert_eq!(vm.stack().len_bytes(), 12);
    messages.advance_frame(1000);
    assert!(font_cell_step(&mut vm, &mut messages).unwrap());
    assert_eq!(messages.text(7).unwrap().glyphs.len(), 5);
    assert_eq!(vm.stack().len_bytes(), 0);
    assert!(vm.pending_system().is_none());
}

#[test]
fn proportional_ruby_aligns_only_matching_middle_dot_runs_to_individual_cells() {
    for (ruby, expected) in [
        (b"\x81\x45\x81\x45".as_slice(), vec![5, 18]),
        (b"\x81\x45".as_slice(), vec![11]),
        (b"\x81\x45\x82\xa6".as_slice(), vec![9, 12]),
    ] {
        let mut bytes = b"{\x82\xa0\x82\xa2/".to_vec();
        bytes.extend_from_slice(ruby);
        bytes.extend_from_slice(b"}\0");
        let script = script_with_text(&font_cell_ruby_code(), &bytes);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        prepare_font_cell_ruby(&mut vm, &mut messages, false);
        assert!(font_cell_step(&mut vm, &mut messages).unwrap());
        let text = messages.text(7).unwrap();
        assert_eq!(
            text.glyphs[2..]
                .iter()
                .map(|g| g.position[0])
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(text.cursor, [26, 4]);
    }
}

#[test]
fn proportional_ruby_keeps_unsigned_centring_and_allows_empty_annotation() {
    for (bytes, expected) in [
        (
            b"{\x82\xa0/\x82\xa6\x82\xa6\x82\xa6\x82\xa6}\0".as_slice(),
            vec![4194301, 2, 7, 12],
        ),
        (b"{\x82\xa0/a}\0".as_slice(), vec![]),
    ] {
        let script = script_with_text(&font_cell_ruby_code(), bytes);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        prepare_font_cell_ruby(&mut vm, &mut messages, false);
        assert!(font_cell_step(&mut vm, &mut messages).unwrap());
        let text = messages.text(7).unwrap();
        assert_eq!(
            text.glyphs[1..]
                .iter()
                .map(|g| g.position[0])
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(text.cursor, [15, 4]);
    }
}

#[test]
fn proportional_ruby_metrics_failure_is_atomic_and_retryable() {
    let script = script_with_text(&font_cell_ruby_code(), b"{\x82\xa0/\x82\xa4}\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    prepare_font_cell_ruby(&mut vm, &mut messages, true);
    let before = messages.text(7).unwrap().clone();
    let pending = vm.pending_system();
    let sp = vm.stack().len_bytes();
    assert!(
        font_cell_step(&mut vm, &mut messages)
            .unwrap_err()
            .to_string()
            .contains("synthetic ruby metrics failure")
    );
    assert_eq!(messages.text(7), Some(&before));
    assert_eq!(vm.pending_system(), pending);
    assert_eq!(vm.stack().len_bytes(), sp);
    messages.set_glyph_metrics(Box::new(RubyAdvances { fail: false }));
    assert!(font_cell_step(&mut vm, &mut messages).unwrap());
    assert_eq!(messages.text(7).unwrap().glyphs[1].position, [6, 0]);
}

#[test]
fn proportional_ruby_bounds_the_original_base_position_array() {
    for count in [32, 33] {
        let mut bytes = vec![b'{'];
        for _ in 0..count {
            bytes.extend_from_slice(b"\x82\xa0");
        }
        bytes.extend_from_slice(b"/\x82\xa4}\0");
        let script = script_with_text(&font_cell_ruby_code(), &bytes);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        prepare_font_cell_ruby(&mut vm, &mut messages, false);
        let before = messages.text(7).unwrap().clone();
        let pending = vm.pending_system();
        let sp = vm.stack().len_bytes();
        let result = font_cell_step(&mut vm, &mut messages);
        if count == 32 {
            assert!(result.unwrap());
            assert_eq!(messages.text(7).unwrap().glyphs.len(), 33);
        } else {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("32 glyph positions")
            );
            assert_eq!(messages.text(7), Some(&before));
            assert_eq!(vm.pending_system(), pending);
            assert_eq!(vm.stack().len_bytes(), sp);
        }
    }
}

#[test]
fn pixel_measurement_uses_advance_width_preserves_pen_and_skips_ruby_annotation() {
    #[derive(Debug)]
    struct Metrics;
    impl cmvs_core::render::message::GlyphMetrics for Metrics {
        fn ink_width(&self, _: &[u8], _: u16, _: u32) -> Result<u32, &'static str> {
            Ok(99)
        }
        fn advance_width(&self, _: &[u8], code: u16, _: u32, _: bool) -> Result<u32, &'static str> {
            Ok(if code == 0x82a0 { 13 } else { 3 })
        }
    }
    let mut code = vec![];
    direct_output(&mut code);
    call(&mut code, 0x23ac, &[1]);
    call(&mut code, 0x211d, &[1, 1]);
    let script = script_with_text(&code, b"\0W{\x82\xa0/\x82\xa2}\\nW\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    messages.set_glyph_metrics(Box::new(Metrics));
    run_font_cells(&mut vm, &mut messages, 5);
    let before = messages.text(1).unwrap().clone();
    run_font_cells(&mut vm, &mut messages, 1);
    assert_eq!(messages.text(1).unwrap().cursor, before.cursor);
    assert_eq!(messages.text(1).unwrap().glyphs, before.glyphs);
    for (slot, expected) in [(0, 1), (1, 16), (2, 2), (4, 3)] {
        assert_eq!(vm.state().system_integer(slot), Some(expected));
    }
    assert_eq!(vm.stack().len_bytes(), 0);
}

#[test]
fn device_window_creation_matches_explicit_viewport_and_cleans_six_words() {
    let mut code = vec![];
    call(&mut code, 0x2140, &[60, 70, 20, 10, 3, 6]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    assert_eq!(vm.stack().len_bytes(), 0);
    assert_eq!(messages.window(6).unwrap().text, 3);
    assert_eq!(messages.text(3), Some(&created_text([10, 20], [70, 60])));
}

#[test]
fn polled_window_output_appends_only_on_initialization_and_never_yields() {
    let mut code = vec![];
    create(&mut code, 6, 6, [0, 0, 300, 100]);
    for initialize in [0, 1, 1] {
        call(&mut code, 0x2159, &[initialize, 0, 8191, 6]);
    }
    let script = script_with_text(&code, b"AB\0");
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    messages.set_record_output(true);
    run(&mut vm, &mut messages, 1);
    for expected in [0, 0, 1] {
        pending(&mut vm);
        assert!(
            messages
                .try_record_poll(&mut vm, cmvs_core::runtime::MessageFlags::default())
                .unwrap()
        );
        assert!(vm.pending_system().is_none());
        assert_eq!(vm.stack().len_bytes(), 0);
        assert_eq!(messages.text(6).unwrap().glyphs.len(), 2);
        assert_eq!(vm.state().system_integer(0), Some(expected));
        if expected == 0 {
            messages.advance_frame(if messages.text(6).unwrap().glyphs[0].elapsed_ms == 0 {
                20
            } else {
                400
            });
        }
    }
}

#[test]
fn direct_text_output_places_glyphs_at_once_and_follows_its_own_layout() {
    // 4 x あ wraps before the fourth; \n; 0x814a; a ruby group draws only its base. The
    // leading NUL is 0x2100's empty face name; the output string starts at offset 1.
    let text = b"\0\x82\xa0\x82\xa0\x82\xa0\x82\xa0\\n\x81\x4a{\x82\xa0/\x82\xa2}\0";
    let mut code = vec![];
    direct_output(&mut code);
    call(&mut code, 0x210b, &[1, 1]);
    let script = script_with_text(&code, text);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 4);
    pending(&mut vm);
    // Without the research output policy the command stays a barrier.
    assert!(!messages.shared_message(&mut vm).unwrap());
    messages.set_record_output(true);
    assert!(messages.shared_message(&mut vm).unwrap());
    assert_eq!(vm.stack().len_bytes(), 0);
    let text = messages.text(1).unwrap();
    let placed: Vec<_> = text
        .glyphs
        .iter()
        .map(|g| (g.code, g.position, g.outline[0]))
        .collect();
    assert_eq!(
        placed,
        [
            (0x82a0, [10, 5], 0),
            (0x82a0, [30, 5], 0),
            (0x82a0, [50, 5], 0),
            (0x82a0, [10, 25], 0),
            (0x814a, [6, 45], 0),
            (0x82a0, [16, 45], 0),
        ]
    );
    assert!(
        text.glyphs
            .iter()
            .all(|g| g.shown && !g.active && g.delay_ms == 0 && g.opacity == 255)
    );
    assert_eq!(text.cursor, [36, 45]);
}

#[test]
fn direct_text_output_rejects_gdi_widths_and_stalling_escapes_atomically() {
    for bad in [
        &b"\0\x82\xa0A\0"[..],
        b"\0\\x\0",
        b"\0\\w\0",
        b"\0{\x82\xa0\0",
    ] {
        let mut code = vec![];
        direct_output(&mut code);
        call(&mut code, 0x210b, &[1, 1]);
        let script = script_with_text(&code, bad);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::default();
        messages.set_record_output(true);
        run(&mut vm, &mut messages, 4);
        let before = messages.text(1).cloned();
        pending(&mut vm);
        let bytes = vm.stack().len_bytes();
        assert!(messages.shared_message(&mut vm).is_err(), "{bad:?}");
        assert_eq!(vm.pending_system().map(|p| p.1), Some(0x10b));
        assert_eq!(vm.stack().len_bytes(), bytes);
        assert_eq!(messages.text(1).cloned(), before);
    }
}

/// Records 0x2152 output of `bytes` into window 0 / text 7 (27-pixel glyphs, 100 delay so
/// a 40 ms reveal interval) and returns the text object.
fn record(bytes: &[u8]) -> TextObject {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 100, 100]);
    call(&mut code, 0x2152, &[0, 0, 0]);
    let program = script_with_text(&code, bytes);
    let mut vm = Machine::new(&program).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 1);
    messages.set_record_output(true);
    pending(&mut vm);
    let mut input = ActionInput::default();
    messages
        .try_record_output(&mut vm, &mut input, wait_flags(false, false))
        .unwrap();
    messages.text(7).unwrap().clone()
}

#[test]
fn wait_escapes_switch_instant_reveal_and_tab_restarts_the_delay() {
    let text = record(b"AB\\wcCD\\wsE\0");
    let timing: Vec<_> = text
        .glyphs
        .iter()
        .map(|g| (g.code, g.delay_ms, g.active, g.shown))
        .collect();
    assert_eq!(
        timing,
        [
            (u16::from(b'A'), 0, true, false),
            (u16::from(b'B'), 40, true, false),
            // `\wc` shows glyphs at once and restarts the delay; `\ws` resumes revealing.
            (u16::from(b'C'), 0, false, true),
            (u16::from(b'D'), 0, false, true),
            (u16::from(b'E'), 0, true, false),
        ]
    );
    let text = record(b"AB\\tC\0");
    let delays: Vec<_> = text.glyphs.iter().map(|g| g.delay_ms).collect();
    assert_eq!(delays, [0, 40, 0]);
    // Unknown `\w` selectors are skipped without changing the mode.
    let text = record(b"A\\wxB\0");
    let delays: Vec<_> = text.glyphs.iter().map(|g| g.delay_ms).collect();
    assert_eq!(delays, [0, 40]);
}

#[test]
fn clear_escape_drops_glyphs_and_returns_the_pen_to_the_area_origin() {
    let text = record(b"AB\\nC\\cD\0");
    let placed: Vec<_> = text
        .glyphs
        .iter()
        .map(|g| (g.code, g.position, g.delay_ms))
        .collect();
    // The delay keeps running across the clear.
    assert_eq!(placed, [(u16::from(b'D'), [0, 0], 120)]);
    assert_eq!(text.cursor, [13, 0]);
}

#[test]
fn window_button_hit_test_reports_hover_click_and_hold_and_consumes_releases() {
    let mut code = vec![];
    create(&mut code, 0, 0, [100, 200, 100, 100]);
    // Button 0 covers x 110..=140, y 220..=260.
    call(&mut code, 0x2191, &[40, 30, 20, 10, 0, 0]);
    call(&mut code, 0x2192, &[0, 0]);
    for _ in 0..5 {
        call(&mut code, 0x2194, &[0]);
    }
    call(&mut code, 0x2194, &[8]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 3);
    let mut input = ActionInput::default();
    let mut query = |pointer: [i32; 2], flags: [bool; 3], input: &mut ActionInput| {
        input.set_pointer(pointer[0], pointer[1]);
        input.set(0, flags[0], flags[1], flags[2]).unwrap();
        pending(&mut vm);
        assert!(messages.shared_window_buttons(&mut vm, input).unwrap());
        let results: Vec<u32> = (4..7)
            .map(|i| vm.state().system_integer(i).unwrap())
            .collect();
        (results, messages.window(0).unwrap().pressed_button)
    };
    // A press on the inclusive far corner records the button and reports holding it.
    assert_eq!(
        query([140, 260], [true, true, false], &mut input),
        (vec![0, 0, 1], 0)
    );
    // Releasing over it is a click; the release is consumed and the record cleared.
    assert_eq!(
        query([140, 260], [false, false, true], &mut input),
        (vec![0, 1, 0], -1)
    );
    assert!(!input.released(0));
    assert_eq!(
        query([141, 261], [false, false, false], &mut input),
        (vec![u32::MAX, 0, 0], -1)
    );
    // Pressed inside, released elsewhere: no click, but the release is still consumed.
    assert_eq!(
        query([110, 220], [true, true, false], &mut input),
        (vec![0, 0, 1], 0)
    );
    assert_eq!(
        query([200, 300], [false, false, true], &mut input),
        (vec![u32::MAX, 0, 0], -1)
    );
    assert!(!input.released(0));
    // Slot 8 only sets an engine flag in the original; the command stays pending here.
    pending(&mut vm);
    assert!(messages.shared_window_buttons(&mut vm, &mut input).is_err());
    assert!(vm.pending_system().is_some());
}

#[test]
fn window_button_state_commands_switch_the_child_source_once() {
    let mut code = vec![];
    create(&mut code, 7, 10, [0, 0, 1280, 54]);
    call(&mut code, 0x2178, &[16, 7]);
    call(&mut code, 0x2180, &[16, 7]);
    call(&mut code, 0x2190, &[0, 0x1_0005, 52, 94, 0, 96, 1, 0, 7]);
    call(&mut code, 0x2192, &[0, 7]);
    call(&mut code, 0x2195, &[0, 7]);
    call(&mut code, 0x2195, &[1, 7]);
    call(&mut code, 0x2196, &[1, 0, 7]);
    call(&mut code, 0x2197, &[0, 7]);
    call(&mut code, 0x2196, &[5, 0, 7]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 5);
    let result = |vm: &mut Machine, messages: &mut MessageHost| {
        pending(vm);
        assert!(messages.shared_message(vm).unwrap());
        vm.state().system_integer(0)
    };
    assert_eq!(result(&mut vm, &mut messages), Some(1));
    assert_eq!(result(&mut vm, &mut messages), Some(0));
    result(&mut vm, &mut messages);
    let window = messages.window(7).unwrap();
    let words = window.object.children[&16]
        .draw
        .as_ref()
        .unwrap()
        .snapshot_words();
    assert_eq!(words[2..6], [96, 0, 94, 52]);
    assert_eq!(window.buttons[0].state_word, 1);
    assert_eq!(result(&mut vm, &mut messages), Some(1));
    // State 5 lies past the five state records.
    pending(&mut vm);
    let bytes = vm.stack().len_bytes();
    assert!(messages.shared_message(&mut vm).is_err());
    assert_eq!(vm.stack().len_bytes(), bytes);
}

#[test]
fn window_draw_query_and_hidden_flag_report_window_state() {
    let mut code = vec![];
    create(&mut code, 0, 0, [0, 0, 100, 100]);
    call(&mut code, 0x2180, &[u32::MAX, 0]);
    call(&mut code, 0x2186, &[77, u32::MAX, 0]);
    call(&mut code, 0x2183, &[20, 10, u32::MAX, 0]);
    call(&mut code, 0x214e, &[1, 0]);
    call(&mut code, 0x214c, &[1, 0]);
    call(&mut code, 0x218d, &[u32::MAX, 0]);
    call(&mut code, 0x214d, &[0]);
    call(&mut code, 0x218d, &[3, 0]);
    let script = script(&code);
    let mut vm = Machine::new(&script).unwrap();
    let mut messages = MessageHost::default();
    run(&mut vm, &mut messages, 7);
    let state = vm.state();
    let words = messages
        .window(0)
        .unwrap()
        .object
        .draw
        .as_ref()
        .unwrap()
        .snapshot_words();
    assert_eq!(
        (0..4)
            .map(|i| state.system_integer(i).unwrap())
            .collect::<Vec<_>>(),
        [77, 10, 20, words[10]]
    );
    assert_eq!(state.system_float_bits(8), Some(words[18]));
    assert_eq!(state.system_float_bits(9), Some(words[19]));
    run(&mut vm, &mut messages, 1);
    assert_eq!(vm.state().system_integer(0), Some(1));
    // A missing child sets an engine flag in the original.
    pending(&mut vm);
    assert!(messages.shared_message(&mut vm).is_err());
}

#[test]
fn font_objects_keep_their_face_glyphs_capture_it_and_the_dialog_refreshes_default_texts() {
    use cmvs_core::host::settings::DEFAULT_FONT_FACE;
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 300, 100]);
    create(&mut code, 1, 8, [0, 100, 300, 100]);
    call(&mut code, 0x2159, &[0, 0, 0, 0]);
    call(&mut code, 0x2106, &[0x8000_0000, 8]);
    call(&mut code, 0x2159, &[0, 0, 0, 0]);
    create(&mut code, 2, 9, [0, 200, 300, 100]);
    let script = script_with_text(&code, b"\x82\xa0\0");
    let mut vm = Machine::new(&script).unwrap();
    vm.state_mut().set_string(0, b"Named").unwrap();
    let mut messages = MessageHost::default();
    messages.set_record_output(true);
    run(&mut vm, &mut messages, 2);
    pending(&mut vm);
    messages
        .try_record_poll(&mut vm, wait_flags(false, false))
        .unwrap();
    // A global change (0x22de write) affects only font objects created later.
    messages.set_default_face(b"New");
    let face = |messages: &MessageHost, slot| messages.text(slot).unwrap().face.to_vec();
    assert_eq!(face(&messages, 7), DEFAULT_FONT_FACE);
    assert_eq!(face(&messages, 8), DEFAULT_FONT_FACE);
    run(&mut vm, &mut messages, 1);
    assert_eq!(face(&messages, 8), b"Named");
    assert_eq!(messages.text(8).unwrap().font_face, b"Named");
    // 0x213d's OK refreshes only texts requesting the default face.
    messages.refresh_default_fonts();
    assert_eq!(face(&messages, 7), b"New");
    assert_eq!(face(&messages, 8), b"Named");
    pending(&mut vm);
    messages
        .try_record_poll(&mut vm, wait_flags(false, false))
        .unwrap();
    let glyphs = &messages.text(7).unwrap().glyphs;
    assert_eq!(
        glyphs.iter().map(|g| g.face.to_vec()).collect::<Vec<_>>(),
        [DEFAULT_FONT_FACE.to_vec(), b"New".to_vec()]
    );
    // A new slot's font object takes the global face at creation.
    run(&mut vm, &mut messages, 1);
    assert_eq!(face(&messages, 9), b"New");
}

#[test]
fn inspected_window_children_share_the_table_for_draw_query_and_destroy() {
    for (id, limit) in [
        ("cmvs-20071117", 256),
        ("cmvs-20120309", 512),
        ("cmvs-20190305", 1024),
        ("cmvs-20190405", 1024),
        ("cmvs-20211006", 1024),
        ("cmvs-20221105", 1024),
    ] {
        let profile = cmvs_core::profile::Registry::builtin().profile(id).unwrap();
        let mut code = vec![];
        create(&mut code, 7, 10, [0, 0, 1280, 54]);
        call(&mut code, 0x2178, &[(limit - 1), 7]);
        call(&mut code, 0x2180, &[(limit - 1), 7]);
        call(&mut code, 0x217b, &[(limit - 1), 7]);
        call(&mut code, 0x2179, &[limit, 7]);
        call(&mut code, 0x2179, &[(limit - 1), 7]);
        call(&mut code, 0x217b, &[(limit - 1), 7]);
        call(&mut code, 0x2178, &[limit, 7]);
        let script = script(&code);
        let mut vm = Machine::new(&script).unwrap();
        let mut messages = MessageHost::for_profile(profile);
        run(&mut vm, &mut messages, 4);
        assert_eq!(vm.state().system_integer(0), Some(1));
        let before = messages.window(7).unwrap().object.clone();
        assert!(before.children[&((limit - 1) as u16)].draw.is_some());
        run(&mut vm, &mut messages, 1);
        assert_eq!(messages.window(7).unwrap().object, before);
        run(&mut vm, &mut messages, 2);
        assert_eq!(vm.state().system_integer(0), Some(0));
        assert!(messages.window(7).unwrap().object.children.is_empty());
        pending(&mut vm);
        assert!(messages.shared_message(&mut vm).is_err());
        assert_eq!(vm.stack().len_bytes(), 8);
        assert_eq!(vm.pending_system().unwrap().1, 0x178);
    }
}

#[test]
fn utf8_message_measurement_and_output_use_unicode_glyph_codes() {
    for font_cells in [false, true] {
        let mut code = vec![];
        direct_output(&mut code);
        call(&mut code, 0x211f, &[1, 1]);
        call(&mut code, 0x210b, &[1, 1]);
        let mut text = b"\0".to_vec();
        text.extend("中é{漢/かん}\0".as_bytes());
        let script = script_with_text(&code, &text);
        let mut vm = Machine::new_with_encoding(&script, cmvs_core::TextEncoding::Utf8).unwrap();
        let mut messages = MessageHost::default();
        messages.set_record_output(true);
        if font_cells {
            run_font_cells(&mut vm, &mut messages, 5);
        } else {
            run(&mut vm, &mut messages, 5);
        }
        // Wide characters count two cells whatever their encoded length.
        assert_eq!(vm.state().system_integer(1), Some(6));
        if font_cells {
            run_font_cells(&mut vm, &mut messages, 1);
        } else {
            run(&mut vm, &mut messages, 1);
        }
        assert_eq!(
            messages
                .text(1)
                .unwrap()
                .glyphs
                .iter()
                .map(|g| g.code)
                .collect::<Vec<_>>(),
            [0x4e2d, 0x00e9, 0x6f22]
        );
        assert_eq!(vm.stack().len_bytes(), 0);
    }
}

#[test]
fn gbk_message_measurement_and_output_share_pairs_including_control_trails() {
    for font_cells in [false, true] {
        let mut code = vec![];
        direct_output(&mut code);
        call(&mut code, 0x211f, &[1, 1]);
        call(&mut code, 0x210b, &[1, 1]);
        // Backslash and ruby delimiters are also valid GBK trail bytes.
        let script = script_with_text(&code, b"\0\xd6\xd0\xce\\{\xd6{/\xce}}\0");
        let mut vm = Machine::new_with_encoding(&script, cmvs_core::TextEncoding::Gbk).unwrap();
        let mut messages = MessageHost::default();
        messages.set_record_output(true);
        if font_cells {
            run_font_cells(&mut vm, &mut messages, 5);
        } else {
            run(&mut vm, &mut messages, 5);
        }
        assert_eq!(vm.state().system_integer(1), Some(6));
        if font_cells {
            run_font_cells(&mut vm, &mut messages, 1);
        } else {
            run(&mut vm, &mut messages, 1);
        }
        assert_eq!(
            messages
                .text(1)
                .unwrap()
                .glyphs
                .iter()
                .map(|g| g.code)
                .collect::<Vec<_>>(),
            [0xd6d0, 0xce5c, 0xd67b]
        );
        assert_eq!(vm.stack().len_bytes(), 0);
    }
}

struct BubbleResult {
    layout_2112: [u32; 3],
    measure_211f: [u32; 3],
    placed: Vec<(u16, [i32; 2])>,
    cursor: [i32; 2],
}

/// Runs `0x2112` (`ruby_layout`), `0x2152` (`append`), and `0x211f` (`measure`) on `bytes`
/// under `encoding` inside an area of `cols` full-width cells (`glyph_size = 30`,
/// `area = [30, 45, (cols + 1) * 30, 300]`, allowing 1 hanging cell before box overflow).
fn run_bubble_case(
    encoding: cmvs_core::TextEncoding,
    cols: u32,
    bytes: &[u8],
    extra_setup: &[(u16, Vec<u32>)],
    font_cells: bool,
) -> BubbleResult {
    let mut code = vec![];
    create(&mut code, 0, 7, [0, 0, 1280, 720]);
    call(&mut code, 0x2143, &[30, 0]);
    call(&mut code, 0x2144, &[15, 0, 0]);
    call(&mut code, 0x2145, &[300, (cols + 1) * 30, 45, 30, 0]);
    call(&mut code, 0x214f, &[30, 30, 0]);
    for (op, words) in extra_setup {
        call(&mut code, *op, words);
    }
    call(&mut code, 0x2112, &[0, 7]);
    call(&mut code, 0x211f, &[0, 7]);
    call(&mut code, 0x2152, &[0, 0, 0]);
    let mut data = bytes.to_vec();
    data.push(0);
    let script = script_with_text(&code, &data);
    let mut vm = Machine::new_with_encoding(&script, encoding).unwrap();
    let mut messages = MessageHost::default();
    messages.set_record_output(true);
    let setup_calls = 5 + extra_setup.len();
    if font_cells {
        run_font_cells(&mut vm, &mut messages, setup_calls);
    } else {
        run(&mut vm, &mut messages, setup_calls);
    }
    // 0x2112: [lines, max_bytes, final_bytes] in sys[0, 1, 4].
    run(&mut vm, &mut messages, 1);
    let layout_2112 = [0, 1, 4].map(|i| vm.state().system_integer(i).unwrap());
    // 0x211f: [max_bytes, lines, final_bytes] in sys[1, 2, 4].
    run(&mut vm, &mut messages, 1);
    let measure_211f = [1, 2, 4].map(|i| vm.state().system_integer(i).unwrap());
    // 0x2152 output recording.
    pending(&mut vm);
    if font_cells {
        let mut input = ActionInput::default();
        let profile = cmvs_core::profile::Registry::builtin()
            .profile("cmvs-20171114")
            .unwrap();
        let mut hosts = cmvs_core::vm::dispatch::Hosts {
            text: Some(cmvs_core::vm::dispatch::TextHosts {
                messages: &mut messages,
                input: &mut input,
                flags: wait_flags(false, false),
            }),
            ..Default::default()
        };
        cmvs_core::vm::dispatch::run(profile.semantics(0x152), &mut vm, &mut hosts).unwrap();
    } else {
        messages
            .try_record_output(
                &mut vm,
                &mut ActionInput::default(),
                wait_flags(false, false),
            )
            .unwrap()
            .unwrap();
    }
    let text = messages.text(7).unwrap();
    let placed: Vec<(u16, [i32; 2])> = text.glyphs.iter().map(|g| (g.code, g.position)).collect();
    BubbleResult {
        layout_2112,
        measure_211f,
        placed,
        cursor: text.cursor,
    }
}

#[test]
fn extended_kinsoku_wraps_bubble_geometries_consistently_for_utf8_and_gbk() {
    struct Case<'a> {
        name: &'a str,
        cols: u32,
        utf8: &'a [u8],
        gbk: &'a [u8],
        expected_2112: [u32; 3],
        expected_line_counts: &'a [usize],
    }
    let cases = [
        // 23-col box, 25 chars ending in `“示例”。`: double closing `”。` pushes `例”。`.
        Case {
            name: "double_close_quote_23",
            cols: 23,
            utf8: "甲乙丙丁戊己庚辛壬癸子丑寅卯辰巳午未申酉“示例”。".as_bytes(),
            gbk: b"\xbc\xd7\xd2\xd2\xb1\xfb\xb6\xa1\xce\xec\xbc\xba\xb8\xfd\xd0\xc1\xc8\xc9\xb9\xef\xd7\xd3\xb3\xf3\xd2\xfa\xc3\xae\xb3\xbd\xcb\xc8\xce\xe7\xce\xb4\xc9\xea\xd3\xcf\xa1\xb0\xca\xbe\xc0\xfd\xa1\xb1\xa1\xa3",
            expected_2112: [2, 44, 6],
            expected_line_counts: &[22, 3],
        },
        // 18-col box, 37 chars: opening `“` at col 18 wraps to line 2 (17 chars on line 1),
        // then double closing `。」` at cols 19..20 of line 2 pushes `样。」` to line 3.
        Case {
            name: "open_quote_and_double_close_18",
            cols: 18,
            utf8: "「测试甲乙丙丁“春风”、“秋雨”、“夏日”、“冬雪”合成排版示例文字样。」".as_bytes(),
            gbk: b"\xa1\xb8\xb2\xe2\xca\xd4\xbc\xd7\xd2\xd2\xb1\xfb\xb6\xa1\xa1\xb0\xb4\xba\xb7\xe7\xa1\xb1\xa1\xa2\xa1\xb0\xc7\xef\xd3\xea\xa1\xb1\xa1\xa2\xa1\xb0\xcf\xc4\xc8\xd5\xa1\xb1\xa1\xa2\xa1\xb0\xb6\xac\xd1\xa9\xa1\xb1\xba\xcf\xb3\xc9\xc5\xc5\xb0\xe6\xca\xbe\xc0\xfd\xce\xc4\xd7\xd6\xd1\xf9\xa1\xa3\xa1\xb9",
            expected_2112: [3, 34, 6],
            expected_line_counts: &[17, 17, 3],
        },
        // 23-col box, 25 chars ending in `。」`: pushes `丑。」` to line 2.
        Case {
            name: "double_close_bracket_23",
            cols: 23,
            utf8: "「合成长句排版验证用例甲乙丙丁戊己庚辛壬癸子丑。」".as_bytes(),
            gbk: b"\xa1\xb8\xba\xcf\xb3\xc9\xb3\xa4\xbe\xe4\xc5\xc5\xb0\xe6\xd1\xe9\xd6\xa4\xd3\xc3\xc0\xfd\xbc\xd7\xd2\xd2\xb1\xfb\xb6\xa1\xce\xec\xbc\xba\xb8\xfd\xd0\xc1\xc8\xc9\xb9\xef\xd7\xd3\xb3\xf3\xa1\xa3\xa1\xb9",
            expected_2112: [2, 44, 6],
            expected_line_counts: &[22, 3],
        },
        // 18-col box, 20 chars ending in `。」`: pushes `庚。」` to line 2.
        Case {
            name: "double_close_bracket_18",
            cols: 18,
            utf8: "「合成短句排版验证用例甲乙丙丁戊己庚。」".as_bytes(),
            gbk: b"\xa1\xb8\xba\xcf\xb3\xc9\xb6\xcc\xbe\xe4\xc5\xc5\xb0\xe6\xd1\xe9\xd6\xa4\xd3\xc3\xc0\xfd\xbc\xd7\xd2\xd2\xb1\xfb\xb6\xa1\xce\xec\xbc\xba\xb8\xfd\xa1\xa3\xa1\xb9",
            expected_2112: [2, 34, 6],
            expected_line_counts: &[17, 3],
        },
        // 18-col box, 19 chars: single closing `」` at col 19 hangs cleanly on 1 line (`cols + 1`).
        Case {
            name: "single_hang_bracket_18",
            cols: 18,
            utf8: "「合成短句排版验证用例甲乙丙丁戊己。」".as_bytes(),
            gbk: b"\xa1\xb8\xba\xcf\xb3\xc9\xb6\xcc\xbe\xe4\xc5\xc5\xb0\xe6\xd1\xe9\xd6\xa4\xd3\xc3\xc0\xfd\xbc\xd7\xd2\xd2\xb1\xfb\xb6\xa1\xce\xec\xbc\xba\xa1\xa3\xa1\xb9",
            expected_2112: [1, 38, 38],
            expected_line_counts: &[19],
        },
    ];

    for case in cases {
        for (encoding, bytes) in [
            (cmvs_core::TextEncoding::Utf8, case.utf8),
            (cmvs_core::TextEncoding::Gbk, case.gbk),
        ] {
            for font_cells in [false, true] {
                let res = run_bubble_case(encoding, case.cols, bytes, &[], font_cells);
                assert_eq!(
                    res.layout_2112, case.expected_2112,
                    "{} {encoding:?} font_cells={font_cells}: 0x2112 mismatch",
                    case.name
                );
                assert_eq!(
                    res.measure_211f[1], case.expected_2112[0],
                    "{} {encoding:?} font_cells={font_cells}: 0x211f line count mismatch",
                    case.name
                );
                // Group rendered glyphs by line (`y = 30 + line * 45`) and check exact counts.
                let mut per_line = vec![0usize; case.expected_line_counts.len()];
                for &(_, [x, y]) in &res.placed {
                    let row = ((y - 30) / 45) as usize;
                    assert_eq!(y, 30 + row as i32 * 45);
                    assert_eq!(x, 30 + per_line[row] as i32 * 30);
                    per_line[row] += 1;
                }
                assert_eq!(
                    per_line, case.expected_line_counts,
                    "{} {encoding:?} font_cells={font_cells}: rendered line counts mismatch",
                    case.name
                );
                let last_row = case.expected_line_counts.len() - 1;
                assert_eq!(
                    res.cursor,
                    [
                        30 + case.expected_line_counts[last_row] as i32 * 30,
                        30 + last_row as i32 * 45
                    ]
                );
            }
        }
    }
}

#[test]
fn extended_kinsoku_handles_opening_runs_anchors_ellipsis_ruby_and_escapes() {
    struct Case<'a> {
        name: &'a str,
        utf8: &'a [u8],
        gbk: &'a [u8],
        expected_counts: &'a [usize],
    }
    // 6-col bubble: area=[30, 45, 7*30=210, 300], glyph_size=30, line_end=210.
    let cases = [
        // Consecutive opening brackets `（「` at cols 5..6 both move to line 2 with `五`.
        Case {
            name: "open_pair",
            utf8: "一二三四（「五」".as_bytes(),
            gbk: b"\xd2\xbb\xb6\xfe\xc8\xfd\xcb\xc4\xa3\xa8\xa1\xb8\xce\xe5\xa1\xb9",
            expected_counts: &[4, 4],
        },
        // Push-out across `“五”。` pulls preceding `“` onto line 2 so `“` does not dangle.
        Case {
            name: "open_push",
            utf8: "一二三四“五”。".as_bytes(),
            gbk: b"\xd2\xbb\xb6\xfe\xc8\xfd\xcb\xc4\xa1\xb0\xce\xe5\xa1\xb1\xa1\xa3",
            expected_counts: &[4, 4],
        },
        // Push-out with trailing closing mark `？` at col 6 pulls anchor `五` + `？` onto line 2.
        Case {
            name: "trail_sf_push",
            utf8: "一二三四五？”。".as_bytes(),
            gbk: b"\xd2\xbb\xb6\xfe\xc8\xfd\xcb\xc4\xce\xe5\xa3\xbf\xa1\xb1\xa1\xa3",
            expected_counts: &[4, 4],
        },
        // Consecutive ellipsis `……` at cols 7..8 pushes `六` onto line 2 without splitting `……`.
        Case {
            name: "ellipsis_push",
            utf8: "一二三四五六……七".as_bytes(),
            gbk: b"\xd2\xbb\xb6\xfe\xc8\xfd\xcb\xc4\xce\xe5\xc1\xf9\xa1\xad\xa1\xad\xc6\xdf",
            expected_counts: &[5, 4],
        },
        // Zero-width `\t` escape between `”` and `。` still treats `”。` as consecutive closing marks.
        Case {
            name: "escape_between_closing",
            utf8: "一二三四五六”\\t。".as_bytes(),
            gbk: b"\xd2\xbb\xb6\xfe\xc8\xfd\xcb\xc4\xce\xe5\xc1\xf9\xa1\xb1\\t\xa1\xa3",
            expected_counts: &[5, 3],
        },
    ];

    for case in cases {
        for (encoding, bytes) in [
            (cmvs_core::TextEncoding::Utf8, case.utf8),
            (cmvs_core::TextEncoding::Gbk, case.gbk),
        ] {
            let res = run_bubble_case(encoding, 6, bytes, &[], false);
            assert_eq!(
                res.layout_2112[0] as usize,
                case.expected_counts.len(),
                "{} {encoding:?}",
                case.name
            );
            let mut per_line = vec![0usize; case.expected_counts.len()];
            for &(_, [_, y]) in &res.placed {
                per_line[((y - 30) / 45) as usize] += 1;
            }
            assert_eq!(per_line, case.expected_counts, "{} {encoding:?}", case.name);
        }
    }

    // Ruby group `{约会/デート}` at cols 5..6 acts as one atomic anchor when `”。` hits cols 7..8:
    // the entire ruby group AND its annotation move onto line 2 cleanly, with ruby_lines == [0, 1].
    for (encoding, bytes) in [
        (
            cmvs_core::TextEncoding::Utf8,
            "一二三四{约会/デート}”。".as_bytes(),
        ),
        (
            cmvs_core::TextEncoding::Gbk,
            &b"\xd2\xbb\xb6\xfe\xc8\xfd\xcb\xc4\x7b\xd4\xbc\xbb\xe1\x2f\xa5\xc7\xa9\x60\xa5\xc8\x7d\xa1\xb1\xa1\xa3"[..],
        ),
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 1280, 720]);
        call(&mut code, 0x2143, &[30, 0]);
        call(&mut code, 0x2144, &[15, 0, 0]);
        call(&mut code, 0x2145, &[300, 7 * 30, 45, 30, 0]);
        call(&mut code, 0x214f, &[30, 30, 0]);
        call(&mut code, 0x2114, &[1, 7]);
        call(&mut code, 0x2115, &[12, 7]);
        call(&mut code, 0x2152, &[0, 0, 0]);
        let mut data = bytes.to_vec();
        data.push(0);
        let script = script_with_text(&code, &data);
        let mut vm = Machine::new_with_encoding(&script, encoding).unwrap();
        let mut messages = MessageHost::default();
        messages.set_record_output(true);
        run(&mut vm, &mut messages, 7);
        pending(&mut vm);
        messages
            .try_record_output(
                &mut vm,
                &mut ActionInput::default(),
                wait_flags(false, false),
            )
            .unwrap()
            .unwrap();
        let text = messages.text(7).unwrap();
        assert_eq!(&text.ruby_lines[..3], &[0, 1, 0], "{encoding:?}");
        let base_ys: Vec<i32> = text
            .glyphs
            .iter()
            .filter(|g| g.size == 30)
            .map(|g| g.position[1])
            .collect();
        // Line 0 (y=30) has 4 base chars (`一二三四`); line 1 (y=30+45+12=87) has `约会”。`.
        assert_eq!(base_ys, [30, 30, 30, 30, 87, 87, 87, 87], "{encoding:?}");
    }
}

#[test]
fn extended_kinsoku_respects_0x211e_limits_handles_narrow_boxes_and_keeps_shift_jis_legacy() {
    // Under UTF-8 with explicit 0x211e max_overflow=0: even single `。` pushes anchor to line 2.
    // With max_overflow=2: double `。」` hangs on line 1.
    for (max_overflow, expected_lines, expected_counts) in
        [(0u32, 2u32, vec![5usize, 2]), (2u32, 1u32, vec![8usize])]
    {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 1280, 720]);
        call(&mut code, 0x2143, &[30, 0]);
        call(&mut code, 0x2144, &[15, 0, 0]);
        call(&mut code, 0x2145, &[300, 7 * 30, 45, 30, 0]);
        call(&mut code, 0x214f, &[30, 30, 0]);
        // Offset 0 = "", offset 1 = text.
        call(&mut code, 0x211e, &[max_overflow, 0, 0, 7]);
        call(&mut code, 0x2152, &[1, 0, 0]);
        let mut data = vec![0u8];
        if max_overflow == 0 {
            data.extend("一二三四五六。".as_bytes());
        } else {
            data.extend("一二三四五六。」".as_bytes());
        }
        data.push(0);
        let script = script_with_text(&code, &data);
        let mut vm = Machine::new_with_encoding(&script, cmvs_core::TextEncoding::Utf8).unwrap();
        let mut messages = MessageHost::default();
        messages.set_record_output(true);
        run(&mut vm, &mut messages, 6);
        pending(&mut vm);
        messages
            .try_record_output(
                &mut vm,
                &mut ActionInput::default(),
                wait_flags(false, false),
            )
            .unwrap()
            .unwrap();
        let mut per_line = vec![0usize; expected_lines as usize];
        for g in &messages.text(7).unwrap().glyphs {
            per_line[((g.position[1] - 30) / 45) as usize] += 1;
        }
        assert_eq!(per_line, expected_counts, "max_overflow={max_overflow}");
    }

    // Very narrow 1-col box with repeated closing punctuation never creates empty lines or loops.
    let res = run_bubble_case(
        cmvs_core::TextEncoding::Utf8,
        1,
        "。。。".as_bytes(),
        &[],
        false,
    );
    assert_eq!(res.layout_2112[0], 2);
    assert_eq!(res.placed.len(), 3);

    // Narrow 2-col box with consecutive opening brackets `一（「五` wraps once before `（`
    // and does NOT split `（` and `「` across separate lines.
    for (encoding, bytes) in [
        (cmvs_core::TextEncoding::Utf8, "一（「五".as_bytes()),
        (
            cmvs_core::TextEncoding::Gbk,
            &b"\xd2\xbb\xa3\xa8\xa1\xb8\xce\xe5"[..],
        ),
    ] {
        let res = run_bubble_case(encoding, 2, bytes, &[], false);
        assert_eq!(res.layout_2112, [3, 4, 2], "{encoding:?} narrow open run");
        let ys: Vec<i32> = res.placed.iter().map(|&(_, [_, y])| y).collect();
        assert_eq!(ys, [30, 75, 75, 120], "{encoding:?} narrow open run");
    }

    // Mid-line appended `0x2152` call: when call 1 leaves cursor at col 5 (`x=180`),
    // call 2 appending `六。」` pushes `六。」` to line 2 because line 1 already has prior content;
    // when call 2 starts with a closing mark `。」。` (no anchor on line 1), it does not push `。`.
    for (part2, expected_ys) in [
        ("六。」".as_bytes(), vec![30, 30, 30, 30, 30, 75, 75, 75]),
        ("。」。".as_bytes(), vec![30, 30, 30, 30, 30, 30, 75, 75]),
    ] {
        let mut code = vec![];
        create(&mut code, 0, 7, [0, 0, 1280, 720]);
        call(&mut code, 0x2143, &[30, 0]);
        call(&mut code, 0x2144, &[15, 0, 0]);
        call(&mut code, 0x2145, &[300, 7 * 30, 45, 30, 0]);
        call(&mut code, 0x214f, &[30, 30, 0]);
        let part1 = "一二三四五".as_bytes();
        let mut data = part1.to_vec();
        data.push(0);
        let offset2 = data.len() as u32;
        data.extend(part2);
        data.push(0);
        call(&mut code, 0x2152, &[0, 0, 0]);
        call(&mut code, 0x2152, &[offset2, 0, 0]);
        let script = script_with_text(&code, &data);
        let mut vm = Machine::new_with_encoding(&script, cmvs_core::TextEncoding::Utf8).unwrap();
        let mut messages = MessageHost::default();
        messages.set_record_output(true);
        run(&mut vm, &mut messages, 5);
        for _ in 0..2 {
            pending(&mut vm);
            messages
                .try_record_output(
                    &mut vm,
                    &mut ActionInput::default(),
                    wait_flags(true, false),
                )
                .unwrap()
                .unwrap();
        }
        let ys: Vec<i32> = messages
            .text(7)
            .unwrap()
            .glyphs
            .iter()
            .map(|g| g.position[1])
            .collect();
        assert_eq!(ys, expected_ys);
    }

    // Shift-JIS keeps exact original behavior: `「` stays at col 6 and `。」` both hang at cols 7..8.
    let sjis_open = b"\x82\xa0\x82\xa2\x82\xa4\x82\xa6\x82\xa8\x81\x75\x82\xa9"; // あいうえお「か
    let res_open = run_bubble_case(cmvs_core::TextEncoding::ShiftJis, 6, sjis_open, &[], false);
    assert_eq!(res_open.layout_2112, [2, 12, 2]);
    let sjis_double_close = b"\x82\xa0\x82\xa2\x82\xa4\x82\xa6\x82\xa8\x82\xa9\x81\x42\x81\x76"; // あいうえおか。」
    let res_close = run_bubble_case(
        cmvs_core::TextEncoding::ShiftJis,
        6,
        sjis_double_close,
        &[],
        false,
    );
    assert_eq!(res_close.layout_2112, [1, 16, 16]);
}
