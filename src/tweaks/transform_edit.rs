use std::{
    arch::asm,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

use anyhow::Context;
use hudhook::imgui::Key;
use memory_rs::{
    generate_aob_pattern,
    internal::{
        injections::{Inject, Injection},
        memory::MemoryPattern,
    },
};
use retour::GenericDetour;

use crate::types::{ComponentBase, GameStateEditor, Transform};

use self::transform_capture::{Capture, Selection};
use super::{Defaults, InjectAt, MemoryRegionExt, Tweak, TweakConfig};

mod transform_capture;

const EDIT_TRANSFORM_DEFAULTS: Defaults<bool> = Defaults::new(true, false);
const SHIFT_COPY_TRANSFORM_DEFAULTS: Defaults<bool> = Defaults::new(true, false);
const TRANSFORM_CAPTURE_DEFAULTS: Defaults<bool> = Defaults::new(false, false);
const IDENTITY: Matrix = [1, 0, 0, 0, 1, 0, 0, 0, 1];

type Matrix = [i32; 9];
type UpdateQuaternionFn = extern "fastcall" fn(*mut Transform);
// Scalar deleting destructor signature used by the game's x64 ABI.
type EditorDestructorFn = extern "system" fn(usize, u32) -> usize;
type SetPlacingComponentFn = extern "fastcall" fn(*mut GameStateEditor, *mut ());

static mut UPDATE_QUATERNION_FN: Option<UpdateQuaternionFn> = None;
static mut EDITOR_DESTRUCTOR_FN: Option<EditorDestructorFn> = None;
static mut SET_PLACING_COMPONENT_FN: Option<SetPlacingComponentFn> = None;

static mut TRANSFORM: Option<*mut Transform> = None;
static SHIFT_HELD: AtomicBool = AtomicBool::new(false);
static FORCE_UPDATE_NEXT_TICK: AtomicBool = AtomicBool::new(false);
static DISABLE_NEXT_TICK: AtomicBool = AtomicBool::new(false);

// Matrix eyedropped via Shift+Ctrl+Click, applied to the placement in constant_render.
static mut PENDING_MATRIX: Matrix = IDENTITY;
static PENDING_APPLY: AtomicBool = AtomicBool::new(false);

// Shift copy and component capture both require placement editing.
static PLACEMENT_EDITING_ENABLED: AtomicBool = AtomicBool::new(EDIT_TRANSFORM_DEFAULTS.default);

pub struct TransformEditTweak {
    capture: Arc<Mutex<Capture>>,
    disable_quaternion_slerp: bool,
    disable_quaternion_slerp_injection: Injection,
}

struct ShiftCopy {
    hook: Injection,
    requested: bool,
    active: bool,
}

impl ShiftCopy {
    fn update(&mut self) {
        let enabled = self.requested && PLACEMENT_EDITING_ENABLED.load(Ordering::Acquire);
        if enabled == self.active {
            return;
        }
        if enabled {
            self.hook.inject();
        } else {
            self.hook.remove_injection();
            PENDING_APPLY.store(false, Ordering::Release);
        }
        self.active = enabled;
    }
}

impl TransformEditTweak {
    fn check_orthonormal(&mut self, matrix: &Matrix) {
        let orthonormal = is_orthonormal(matrix);
        if orthonormal == self.disable_quaternion_slerp {
            self.disable_quaternion_slerp = !self.disable_quaternion_slerp;
            if self.disable_quaternion_slerp {
                self.disable_quaternion_slerp_injection.inject();
            } else {
                self.disable_quaternion_slerp_injection.remove_injection();
                Self::force_update_quaternion();
            }
        }
    }

    fn matrix(captured: Option<Selection>) -> Option<Matrix> {
        captured
            .map(|selection| selection.matrix)
            .or_else(|| unsafe { TRANSFORM.map(|tr| (*tr).rotation_mat3i_cur) })
    }

    fn set_matrix(&mut self, captured: Option<Selection>, matrix: Matrix) {
        if let Some(selection) = captured {
            transform_capture::edit(selection, matrix);
        } else if let Some(tr) = unsafe { TRANSFORM } {
            unsafe {
                (*tr).rotation_mat3i_cur = matrix;
                (*tr).rotation_mat3i_prev = matrix;
                (*tr).rotation_mat3f_cur = matrix.map(|i| i as _);
            }
            self.check_orthonormal(&matrix);
        }
    }

    fn reset_transform(&mut self) {
        self.set_matrix(None, IDENTITY);
        Self::force_update_quaternion();
    }

    fn force_update_quaternion() {
        if let Some(tr) = unsafe { TRANSFORM } {
            update_quaternion_hook(tr);
        }
    }
}

impl TweakConfig for TransformEditTweak {
    const CONFIG_ID: &'static str = "transform_edit_tweak";
}

impl Tweak for TransformEditTweak {
    #[allow(clippy::too_many_lines)]
    fn new(builder: &mut super::TweakBuilder) -> anyhow::Result<Self>
    where
        Self: Sized,
    {
        builder.set_category(Some("Editor"));

        let update_quaternion_detour = unsafe {
            // update quaternion function
            #[rustfmt::skip]
            let memory_pattern = generate_aob_pattern![
                0x40, 0x53,                                                // PUSH       RBX
                0x48, 0x81, 0xec, 0x80, 0x00, 0x00, 0x00,                  // SUB        RSP,0x80
                0x48, 0x8b, 0x05, _, _, _, _,                              // MOV        RAX,qword ptr _
                0x48, 0x33, 0xc4,                                          // XOR        RAX,RSP
                0x48, 0x89, 0x44, 0x24, 0x70,                              // MOV        qword ptr [RSP + local_18],RAX
                0x48, 0x8b, 0xd9,                                          // MOV        RBX,transform
                0xc7, 0x81, 0x1c, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00 // MOV        dword ptr [RCX + transform->field33_0x11c],0x0

            ];
            let update_quaternion_fn_addr = builder
                .region
                .scan_aob_single(&memory_pattern)
                .context("Error finding update_quaternion addr")?;

            let det = GenericDetour::new(
                std::mem::transmute::<usize, UpdateQuaternionFn>(update_quaternion_fn_addr),
                update_quaternion_hook,
            )?;
            UPDATE_QUATERNION_FN = Some(std::mem::transmute::<&(), UpdateQuaternionFn>(
                det.trampoline(),
            ));

            det
        };

        let editor_destructor_detour = unsafe {
            #[no_mangle]
            extern "system" fn editor_destructor_hook(editor: usize, flags: u32) -> usize {
                unsafe {
                    TRANSFORM = None;
                    transform_capture::clear_capture();
                    PENDING_APPLY.store(false, Ordering::Release);

                    let editor_destructor: EditorDestructorFn =
                        EDITOR_DESTRUCTOR_FN.unwrap_unchecked();
                    let result = editor_destructor(editor, flags);

                    // update_quaternion_hook may have run inside the original destructor.
                    // Do not leave a pointer to the editor after its destruction.
                    TRANSFORM = None;
                    transform_capture::clear_capture();
                    PENDING_APPLY.store(false, Ordering::Release);

                    result
                }
            }

            // Scalar deleting destructor of c_game_state_vehicle_editor (Stormworks 1.15.28).
            // Its final MOV EDX, 0x9D30 is the editor object's allocation size.
            #[rustfmt::skip]
            let memory_pattern = generate_aob_pattern![
                0x48, 0x89, 0x5c, 0x24, 0x08,         // MOV    [RSP+0x8],RBX
                0x57,                                 // PUSH   RDI
                0x48, 0x83, 0xec, 0x20,               // SUB    RSP,0x20
                0x8b, 0xda,                           // MOV    EBX,EDX
                0x48, 0x8b, 0xf9,                     // MOV    RDI,RCX
                0xe8, _, _, _, _,                     // CALL   ~c_game_state_vehicle_editor
                0xf6, 0xc3, 0x01,                     // TEST   BL,1
                0x74, _,                              // JZ
                0xba, 0x30, 0x9d, 0x00, 0x00          // MOV    EDX,0x9D30 (object size on 1.15.28)
            ];
            let editor_destructor_fn_addr = builder
                .region
                .scan_aob_single(&memory_pattern)
                .context("Error finding editor_destructor addr")?;

            let det = GenericDetour::new(
                std::mem::transmute::<usize, EditorDestructorFn>(editor_destructor_fn_addr),
                editor_destructor_hook,
            )?;
            EDITOR_DESTRUCTOR_FN = Some(std::mem::transmute::<&(), EditorDestructorFn>(
                det.trampoline(),
            ));

            det
        };

        #[rustfmt::skip]
        let disable_quaternion_slerp_injection = builder.injection(
            // call that sets display matrix to interpolated quaternion
            generate_aob_pattern![
                0x48, 0x8d, 0x93, 0xc0, 0x00, 0x00, 0x00, // LEA        RDX,[RBX + 0xc0]
                0x48, 0x8d, 0x4c, 0x24, 0x20,             // LEA        RCX,[RSP + 0x20]
                0xe8, _, _, _, _                          // CALL       quaternion_to_matrix3f
            ],
            // NOP the CALL
            vec![0x90; 5],
            InjectAt::End,
        ).context("Error finding quaternion slerp copy addr")?;

        // EAX here ends up being an increment count for a loop
        // but some matrices cause it to calculate 0 so the loop hangs
        #[rustfmt::skip]
        let memory_pattern = generate_aob_pattern![
            0x41, 0x03, 0xc6,       // ADD        EAX,R14D
            0x8b, 0x4d, 0x18,       // MOV        ECX,dword ptr [RBP + 0x18]
            0x41, 0x0f, 0xaf, 0xc9, // IMUL       ECX,R9D
            0x03, 0xc1,             // ADD        EAX,ECX
            0x99,                   // CDQ
            0x33, 0xc2,             // XOR        EAX,EDX
            0x2b, 0xc2              // SUB        EAX,EDX
        ];

        let safety_check_inject = builder
            .injection(
                &memory_pattern,
                {
                    // CALL safety_check
                    let mut inject = vec![0xff, 0x15, 0x02, 0x00, 0x00, 0x00, 0xeb, 0x08];
                    inject.extend_from_slice(&(safety_check as usize).to_le_bytes());
                    // pad with NOP
                    inject.resize(memory_pattern.size, 0x90);
                    inject
                },
                InjectAt::Start,
            )
            .context("Error finding safety check addr")?;

        let memory_pattern = eyedropper_pattern();

        #[rustfmt::skip]
        let hook_ctrl_click_injection = builder
            .injection(
                &memory_pattern,
                {
                    let mut inject = vec![
                        0x48, 0x8b, 0xd6, // MOV  RDX,RSI   (editor)
                        0x48, 0xb8,       // MOV  RAX,imm64
                    ];
                    inject.extend_from_slice(&(hook_ctrl_click as usize).to_le_bytes());
                    inject.extend_from_slice(&[0xff, 0xd0]); // CALL RAX
                    inject.extend_from_slice(&[0x48, 0x8b, 0x4d, 0x88]); // MOV RCX,[RBP-0x78]
                    // pad with NOP
                    inject.resize(memory_pattern.size, 0x90);
                    inject
                },
                InjectAt::Start,
            )
            .context("Error finding ctrl click addr")?;

        let set_placing = unsafe {
            let target = call_target(
                hook_ctrl_click_injection.entry_point,
                &hook_ctrl_click_injection.f_orig,
                memory_pattern.size - 9,
            )
            .context("Error locating set_placing_component")?;
            let set_placing = std::mem::transmute::<usize, SetPlacingComponentFn>(target);
            SET_PLACING_COMPONENT_FN = Some(set_placing);
            set_placing
        };

        let capture = Arc::new(Mutex::new(Capture::new(
            builder.region,
            set_placing,
            hook_ctrl_click_injection.entry_point,
        )));
        let shift_copy = Arc::new(Mutex::new(ShiftCopy {
            hook: hook_ctrl_click_injection,
            requested: false,
            active: false,
        }));

        let placement_capture = capture.clone();
        let placement_shift = shift_copy.clone();
        builder
            .toggle("Placement Transform Editing", EDIT_TRANSFORM_DEFAULTS)
            .tooltip("If enabled, allows editing the placement transform.\nA grid of numbers allow you to edit the 3x3 rotation matrix of the component being placed (same as in xml).\nYou can also increment (or hold Alt to decrement) using Numpad 1-9 (make sure NumLock is on).\nNumpad 0 resets the matrix.\n(You may have to rotate a component in-editor once before it works)")
            .config_key("placement_transform_editing")
            .injection(safety_check_inject, false)
            .detour(update_quaternion_detour, false)
            .detour(editor_destructor_detour, false)
            .on_value_changed(move |enabled| {
                PLACEMENT_EDITING_ENABLED.store(enabled, Ordering::Release);
                placement_capture.lock().unwrap().update();
                placement_shift.lock().unwrap().update();
                if !enabled {
                    FORCE_UPDATE_NEXT_TICK.store(true, Ordering::Release);
                    DISABLE_NEXT_TICK.store(true, Ordering::Release);
                }
            })
            .build()?;

        builder
            .toggle("Shift Copies Transform", SHIFT_COPY_TRANSFORM_DEFAULTS)
            .tooltip("If enabled, holding Shift while using Ctrl+Click to eyedrop component will copy the component's transform.\nRequires Placement Transform Editing to be enabled.")
            .config_key("shift_copies_transform")
            .on_value_changed(move |enabled| {
                let mut shift = shift_copy.lock().unwrap();
                shift.requested = enabled;
                shift.update();
            })
            .disabled_when(|| !PLACEMENT_EDITING_ENABLED.load(Ordering::Acquire))
            .build()?;

        let capture_toggle = capture.clone();
        builder
            .toggle("Component Transform Capture\n(Experimental)", TRANSFORM_CAPTURE_DEFAULTS)
            .tooltip("If enabled, holding Ctrl while using 'Camera Set Origin' button over a component allows to edit its transform.\nRequires Placement Transform Editing to be enabled.")
            .config_key("installed_component_editing")
            .on_value_changed(move |enabled| {
                let mut capture = capture_toggle.lock().unwrap();
                capture.requested = enabled;
                capture.update();
            })
            .disabled_when(|| !PLACEMENT_EDITING_ENABLED.load(Ordering::Acquire))
            .build()?;

        Ok(Self {
            capture,
            disable_quaternion_slerp: false,
            disable_quaternion_slerp_injection,
        })
    }

    fn uninit(&mut self) -> anyhow::Result<()> {
        self.reset_transform();
        let result = self.capture.lock().unwrap().disable();
        PENDING_APPLY.store(false, Ordering::Release);
        self.disable_quaternion_slerp_injection.remove_injection();

        result
    }

    fn render_category(
        &mut self,
        ui: &hudhook::imgui::Ui,
        category: Option<&str>,
    ) -> anyhow::Result<()> {
        if category.is_none() {
            if let Some(error) = &self.capture.lock().unwrap().error {
                ui.text_wrapped(format!(
                    "Component Transform Capture unavailable: {error:#}"
                ));
            }
            let captured = transform_capture::snapshot();
            if let Some(mut next) = Self::matrix(captured) {
                ui.separator();
                ui.text(if captured.is_some() {
                    "Component Transform Capture"
                } else {
                    "Editor Placement Transform"
                });
                if let Some(selection) = captured {
                    if ui.button("Release component") {
                        transform_capture::clear_capture();
                        return Ok(());
                    }
                    if let Some(error) = selection.error {
                        ui.text_wrapped(error);
                    }
                }
                let id = if captured.is_some() {
                    "capture"
                } else {
                    "placement"
                };
                let _id = ui.push_id(id);
                let mut changed = false;

                for i in 0..9 {
                    if i % 3 != 0 {
                        ui.same_line();
                    }
                    ui.set_next_item_width(80.0);
                    if ui.input_int(format!("{}", i + 1), &mut next[i]).build() {
                        changed = true;
                    }
                }
                if changed {
                    self.set_matrix(captured, next);
                }
            }
        }

        Ok(())
    }

    fn constant_render(&mut self, ui: &hudhook::imgui::Ui) -> anyhow::Result<()> {
        if let Some(idx) = [
            Key::Keypad7,
            Key::Keypad8,
            Key::Keypad9,
            Key::Keypad4,
            Key::Keypad5,
            Key::Keypad6,
            Key::Keypad1,
            Key::Keypad2,
            Key::Keypad3,
        ]
        .into_iter()
        .position(|key| ui.is_key_pressed(key))
        {
            let captured = transform_capture::snapshot();
            if let Some(mut matrix) = Self::matrix(captured) {
                let add = if ui.is_key_down(Key::LeftAlt) { -1 } else { 1 };
                matrix[idx] = matrix[idx].saturating_add(add);
                self.set_matrix(captured, matrix);
            }
        } else if ui.is_key_pressed(Key::Keypad0) {
            if let Some(selection) = transform_capture::snapshot() {
                self.set_matrix(Some(selection), IDENTITY);
            } else {
                self.reset_transform();
            }
        }

        if PENDING_APPLY.load(Ordering::Acquire) && unsafe { TRANSFORM }.is_some() {
            self.set_matrix(None, unsafe { PENDING_MATRIX });
            Self::force_update_quaternion();
            PENDING_APPLY.store(false, Ordering::Release);
        }

        if let Some(tr) = unsafe { TRANSFORM } {
            unsafe {
                self.check_orthonormal(&(*tr).rotation_mat3i_cur);
            }
        }

        if FORCE_UPDATE_NEXT_TICK.load(Ordering::Acquire) {
            FORCE_UPDATE_NEXT_TICK.store(false, Ordering::Release);

            if let Some(matrix) = Self::matrix(None) {
                self.set_matrix(None, matrix);
            }
            Self::force_update_quaternion();
        }

        if DISABLE_NEXT_TICK.load(Ordering::Acquire) {
            DISABLE_NEXT_TICK.store(false, Ordering::Release);
            self.reset_transform();
            unsafe {
                TRANSFORM = None;
            }
        }

        SHIFT_HELD.store(ui.is_key_down(Key::LeftShift), Ordering::Release);

        Ok(())
    }
}

#[no_mangle]
extern "fastcall" fn update_quaternion_hook(tr: *mut Transform) {
    unsafe {
        let update_quaternion: UpdateQuaternionFn = UPDATE_QUATERNION_FN.unwrap_unchecked();
        update_quaternion(tr);

        #[allow(clippy::cast_precision_loss)]
        if !is_orthonormal(&(*tr).rotation_mat3i_cur) {
            (*tr).rotation_mat3f_cur = (*tr).rotation_mat3i_cur.map(|i| i as _);
        }
        TRANSFORM = Some(tr);
    }
}

#[rustfmt::skip]
fn eyedropper_pattern() -> MemoryPattern {
    const FLIP_TYPE: u8 = std::mem::offset_of!(ComponentBase, flip_type) as u8;
    generate_aob_pattern![
        0x48, 0x8b, 0x51, FLIP_TYPE, // MOV        RDX,qword ptr [RCX + flip_type]
        0x48, 0x8b, 0x12,            // MOV        RDX,qword ptr [RDX]
        0x48, 0x8b, 0xce,            // MOV        RCX,RSI                      (RSI = editor)
        0xe8, _, _, _, _,            // CALL       set_placing_component
        0x48, 0x8b, 0x4d, 0x88       // MOV        RCX,qword ptr [RBP - 0x78]
    ]
}

fn call_target(base: usize, code: &[u8], index: usize) -> anyhow::Result<usize> {
    let call = code.get(index..index + 5).context("Truncated CALL")?;
    anyhow::ensure!(call[0] == 0xe8, "Expected CALL rel32");
    let displacement = i32::from_le_bytes(call[1..].try_into()?);
    Ok((base + index + 5).wrapping_add_signed(displacement as isize))
}

fn determinant(matrix: &Matrix) -> i32 {
    matrix[0] * (matrix[4] * matrix[8] - matrix[7] * matrix[5])
        - matrix[1] * (matrix[3] * matrix[8] - matrix[5] * matrix[6])
        + matrix[2] * (matrix[3] * matrix[7] - matrix[4] * matrix[6])
}

fn is_orthonormal(matrix: &Matrix) -> bool {
    fn dot(a: &[i32], b: &[i32]) -> i32 {
        a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
    }

    fn magnitude_sq(v: &[i32]) -> i32 {
        dot(v, v)
    }

    let col1 = [matrix[0], matrix[3], matrix[6]];
    let col2 = [matrix[1], matrix[4], matrix[7]];
    let col3 = [matrix[2], matrix[5], matrix[8]];

    let is_normalized =
        magnitude_sq(&col1) == 1 && magnitude_sq(&col2) == 1 && magnitude_sq(&col3) == 1;
    let is_orthogonal = dot(&col1, &col2) == 0 && dot(&col1, &col3) == 0 && dot(&col2, &col3) == 0;
    let is_det_positive = determinant(matrix) >= 0;

    is_normalized && is_orthogonal && is_det_positive
}

#[no_mangle]
extern "stdcall" fn safety_check() {
    unsafe {
        // safety check that increments are at least 1
        // EDX is overwritten immediately after so safe to use for work
        asm!(
            // original
            "ADD        EAX,R14D",
            "MOV        ECX,dword ptr [RBP + 0x18]",
            "IMUL       ECX,R9D",
            "ADD        EAX,ECX",
            "CDQ",
            "XOR        EAX,EDX",
            "SUB        EAX,EDX",
            // if eax == 0 { eax = 1; }
            "TEST       EAX,EAX",
            "MOV        EDX,1",
            "CMOVZ      EAX,EDX",
            // save RAX
            "PUSH       RAX",
            // if [RSP + 0x78] == 0 { [RSP + 0x78] = 1 }
            "MOV        EAX,[RSP + 0x8 + 0x8 + 0x78]",
            "TEST       EAX,EAX",
            "MOV        EDX,1",
            "CMOVZ      EAX,EDX",
            "MOV        [RSP + 0x8 + 0x8 + 0x78],EAX",
            // if [RBP + -0x68] == 0 { [RBP + -0x68] = 1 }
            "MOV        EAX,[RBP + -0x68]",
            "TEST       EAX,EAX",
            "MOV        EDX,1",
            "CMOVZ      EAX,EDX",
            "MOV        [RBP + -0x68],EAX",
            // restore RAX
            "POP        RAX",
            options(nostack),
        );
    }
}

#[no_mangle]
extern "stdcall" fn hook_ctrl_click() {
    unsafe {
        let editor: *mut GameStateEditor;
        let component: *mut ComponentBase;
        // The injection leaves the component in RCX and moves the editor into RDX.
        asm!(
            "",
            out("rcx") component,
            out("rdx") editor,
            options(nostack),
        );

        #[allow(clippy::ptr_as_ptr)]
        let component_type = (*component).flip_type as *mut *mut ();
        let set_placing_component: SetPlacingComponentFn =
            SET_PLACING_COMPONENT_FN.unwrap_unchecked();
        set_placing_component(editor, *component_type);

        if SHIFT_HELD.load(Ordering::Acquire) {
            PENDING_MATRIX = (*component).matrix;
            PENDING_APPLY.store(true, Ordering::Release);

            // Mirrored blocks use a different flip_type.
            (*editor).placing_flip_type = (*component).flip_type;
        }
    }
}
