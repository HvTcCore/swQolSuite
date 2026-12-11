use std::{
    arch::asm,
    sync::{
        atomic::{AtomicBool, AtomicPtr, Ordering},
        Mutex,
    },
};

use anyhow::Context;
use hudhook::imgui::Key;
use memory_rs::{
    generate_aob_pattern,
    internal::injections::{Inject, Injection},
};
use retour::GenericDetour;

use crate::types::{ComponentBase, GameStateEditor, Transform};

use super::{Defaults, InjectAt, MemoryRegionExt, Tweak, TweakConfig};

const EDIT_TRANSFORM_DEFAULTS: Defaults<bool> = Defaults::new(true, false);
const SHIFT_COPY_TRANSFORM_DEFAULTS: Defaults<bool> = Defaults::new(true, false);
/* const CTRL_CLICK_EDIT_DEFAULTS: Defaults<bool> = Defaults::new(false, false); */ //Disabled due to critically unstable. Tag: TransformCapture

type UpdateQuaternionFn = extern "fastcall" fn(*mut Transform);
// Scalar deleting destructor signature used by the game's x64 ABI.
type EditorDestructorFn = extern "system" fn(usize, u32) -> usize;
type SetPlacingComponentFn = extern "fastcall" fn(*mut GameStateEditor, *mut ());
type RebuildBodyMeshesFn = extern "fastcall" fn(*mut (), *mut (), u8);

static mut UPDATE_QUATERNION_FN: Option<UpdateQuaternionFn> = None;
static mut EDITOR_DESTRUCTOR_FN: Option<EditorDestructorFn> = None;
static mut SET_PLACING_COMPONENT_FN: Option<SetPlacingComponentFn> = None;
static mut REBUILD_BODY_MESHES_FN: Option<RebuildBodyMeshesFn> = None;

static mut TRANSFORM: Option<*mut Transform> = None;
static EDITED_COMPONENT: AtomicPtr<ComponentBase> = AtomicPtr::new(std::ptr::null_mut());
// Serialize rebuilds and keep the last valid argument set together.
static LAST_REBUILD_ARGS: Mutex<Option<(usize, usize, u8)>> = Mutex::new(None);
static REFRESH_BODY_MESHES: AtomicBool = AtomicBool::new(false);
static SHIFT_HELD: AtomicBool = AtomicBool::new(false);
static SHIFT_COPY_ENABLED: AtomicBool = AtomicBool::new(SHIFT_COPY_TRANSFORM_DEFAULTS.default);
/* static CTRL_CLICK_EDIT_ENABLED: AtomicBool = AtomicBool::new(CTRL_CLICK_EDIT_DEFAULTS.default); */ //Disabled due to critically unstable. Tag: TransformCapture
static FORCE_UPDATE_NEXT_TICK: AtomicBool = AtomicBool::new(false);
static DISABLE_NEXT_TICK: AtomicBool = AtomicBool::new(false);

// Matrix eyedropped via Shift+Ctrl+Click, applied to the placement in constant_render.
static mut PENDING_MATRIX: [i32; 9] = [1, 0, 0, 0, 1, 0, 0, 0, 1];
static PENDING_APPLY: AtomicBool = AtomicBool::new(false);

// Whether "Placement Transform Editing" is enabled. "Shift Copies Transform" depends
// on it (it sets TRANSFORM and handles non-orthonormal matrices), so its toggle is
// greyed out when this is off. "Component Transform Capture" also depends on it.
// Initialised to the Placement tweak's default.
static PLACEMENT_EDITING_ENABLED: AtomicBool = AtomicBool::new(EDIT_TRANSFORM_DEFAULTS.default);

fn clear_capture() {
    EDITED_COMPONENT.store(std::ptr::null_mut(), Ordering::Release);
}

fn clear_rebuild_args() {
    *LAST_REBUILD_ARGS.lock().unwrap() = None;
    REFRESH_BODY_MESHES.store(false, Ordering::Release);
}

fn refresh_body_meshes() -> bool {
    let args = LAST_REBUILD_ARGS.lock().unwrap();
    let Some((vehicle, context, flag)) = *args else {
        return false;
    };
    if vehicle == 0 || context == 0 {
        return false;
    }
    unsafe {
        REBUILD_BODY_MESHES_FN.unwrap_unchecked()(
            vehicle as *mut (),
            context as *mut (),
            flag,
        );
    }
    true
}

pub struct TransformEditTweak {
    disable_quaternion_slerp: bool,
    disable_quaternion_slerp_injection: Injection,
    safety_check_inject: Injection,
}

impl TransformEditTweak {
    fn check_orthonormal(&mut self, matrix: &[i32; 9]) {
        let orthonormal = is_orthonormal(matrix);
        if orthonormal == self.disable_quaternion_slerp {
            self.disable_quaternion_slerp = !self.disable_quaternion_slerp;
            if self.disable_quaternion_slerp {
                self.disable_quaternion_slerp_injection.inject();
                self.safety_check_inject.inject();
            } else {
                self.disable_quaternion_slerp_injection.remove_injection();
                self.safety_check_inject.remove_injection();
                Self::force_update_quaternion();
            }
        }
    }

    fn reset_transform(&mut self) {
        if let Some(tr) = unsafe { TRANSFORM } {
            #[allow(clippy::cast_precision_loss)]
            unsafe {
                (*tr).rotation_mat3i_cur = [1, 0, 0, 0, 1, 0, 0, 0, 1];
                (*tr).rotation_mat3i_prev = (*tr).rotation_mat3i_cur;
                (*tr).rotation_mat3f_cur = (*tr).rotation_mat3i_cur.map(|i| i as _);
                self.check_orthonormal(&(*tr).rotation_mat3i_cur);
                Self::force_update_quaternion();
            }
        }
    }

    fn force_update_quaternion() {
        unsafe {
            if let (Some(update_quaternion), Some(tr)) = (UPDATE_QUATERNION_FN, TRANSFORM) {
                update_quaternion(tr);
            }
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
            #[no_mangle]
            extern "fastcall" fn update_quaternion_hook(tr: *mut Transform) {
                unsafe {
                    let update_quaternion: UpdateQuaternionFn =
                        UPDATE_QUATERNION_FN.unwrap_unchecked();
                    update_quaternion(tr);

                    #[allow(clippy::cast_precision_loss)]
                    if !is_orthonormal(&(*tr).rotation_mat3i_cur) {
                        (*tr).rotation_mat3f_cur = (*tr).rotation_mat3i_cur.map(|i| i as _);
                    }
                    TRANSFORM = Some(tr);
                }
            }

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
                    clear_capture();
                    clear_rebuild_args();
                    PENDING_APPLY.store(false, Ordering::Release);

                    let editor_destructor: EditorDestructorFn =
                        EDITOR_DESTRUCTOR_FN.unwrap_unchecked();
                    let result = editor_destructor(editor, flags);

                    // update_quaternion_hook may have run inside the original destructor.
                    // Do not leave a pointer to the editor after its destruction.
                    TRANSFORM = None;
                    clear_capture();
                    clear_rebuild_args();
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

        let mut safety_check_inject = builder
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

        safety_check_inject.inject();

        #[rustfmt::skip]
        let memory_pattern = generate_aob_pattern![
            0x48, 0x8b, 0x51, 0x58,      // MOV        RDX,qword ptr [RCX + 0x58]  (component is in RCX now)
            0x48, 0x8b, 0x12,            // MOV        RDX,qword ptr [RDX]
            0x48, 0x8b, 0xce,            // MOV        RCX,RSI                      (RSI = editor)
            0xe8, _, _, _, _,            // CALL       set_placing_component
            0x48, 0x8b, 0x4d, 0x88       // MOV        RCX,qword ptr [RBP - 0x78]
        ];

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

        let set_placing_component_detour = unsafe {
            #[no_mangle]
            extern "fastcall" fn set_placing_component_hook(
                editor: *mut GameStateEditor,
                component_type: *mut (),
            ) {
                clear_capture();
                unsafe {
                    SET_PLACING_COMPONENT_FN.unwrap_unchecked()(editor, component_type);
                }
            }

            let call_addr = hook_ctrl_click_injection.entry_point + memory_pattern.size - 9;
            let target = (call_addr + 5).wrapping_add_signed(
                std::ptr::read_unaligned((call_addr + 1) as *const i32) as isize,
            );
            let det = GenericDetour::new(
                std::mem::transmute::<usize, SetPlacingComponentFn>(target),
                set_placing_component_hook,
            )?;
            SET_PLACING_COMPONENT_FN = Some(std::mem::transmute::<&(), SetPlacingComponentFn>(
                det.trampoline(),
            ));
            det
        };

        // The game calls this after a component is placed or deleted to rebuild the vehicle meshes.
        #[rustfmt::skip]
        let rebuild_body_meshes_pattern = generate_aob_pattern![
            0x44, 0x88, 0x44, 0x24, 0x18,       // MOV      [RSP+0x18],R8B
            0x48, 0x89, 0x54, 0x24, 0x10,       // MOV      [RSP+0x10],RDX
            0x48, 0x89, 0x4c, 0x24, 0x08,       // MOV      [RSP+0x8],RCX
            0x55,                               // PUSH     RBP
			0x53,                               // PUSH     RBX
			0x56,                               // PUSH     RSI
			0x57,                               // PUSH     RDI
			0x41, 0x54,                         // PUSH     r12
			0x41, 0x55,                         // PUSH     r13
			0x41, 0x56,                         // PUSH     r14
			0x41, 0x57,                         // PUSH     r15
            0x48, 0x8b, 0xec                    // MOV      RBP,RSP
        ];

        let rebuild_body_meshes_detour = unsafe {
            #[no_mangle]
            extern "fastcall" fn rebuild_body_meshes_hook(
                vehicle: *mut (),
                context: *mut (),
                flag: u8,
            ) {
                clear_capture();

                let mut args = LAST_REBUILD_ARGS.lock().unwrap();
                unsafe {
                    REBUILD_BODY_MESHES_FN.unwrap_unchecked()(vehicle, context, flag);
                }
                *args = Some((vehicle as usize, context as usize, flag));
            }

            let addr = builder.region.scan_aob_single(&rebuild_body_meshes_pattern)
                .context("Error finding body mesh rebuild addr")?;
            let det = GenericDetour::new(
                std::mem::transmute::<usize, RebuildBodyMeshesFn>(addr),
                rebuild_body_meshes_hook,
            )?;
            REBUILD_BODY_MESHES_FN = Some(std::mem::transmute::<&(), RebuildBodyMeshesFn>(
                det.trampoline(),
            ));
            det
        };

        builder
            .toggle("Shift Copies Transform", SHIFT_COPY_TRANSFORM_DEFAULTS)
            .tooltip("If enabled, holding Shift while using Ctrl+Click to eyedrop component will copy the component's transform.\nRequires Placement Transform Editing to be enabled.")
            .config_key("shift_copies_transform")
            .on_value_changed(|enabled| SHIFT_COPY_ENABLED.store(enabled, Ordering::Release))
            .disabled_when(|| !PLACEMENT_EDITING_ENABLED.load(Ordering::Acquire))
            .build()?;

/*         builder
            .toggle("Component Transform Capture (experimental)", CTRL_CLICK_EDIT_DEFAULTS)
            .tooltip("If enabled, Ctrl+Click an installed component to capture its transform and edit it directly.\nRequires Placement Transform Editing to be enabled.\nSometimes it requies place/remove component (any) to fix realtime size update\n[Experimental&Risky, may be produce ghost components]")
            .config_key("ctrl_click_edits_transform")
            .on_value_changed(|enabled| {
                CTRL_CLICK_EDIT_ENABLED.store(enabled, Ordering::Release);
                if !enabled {
                    clear_capture();
                }
            })
            .disabled_when(|| !PLACEMENT_EDITING_ENABLED.load(Ordering::Acquire))
            .build()?; */ //Disabled due to critically unstable. Tag: TransformCapture

        builder
            .toggle("Placement Transform Editing", EDIT_TRANSFORM_DEFAULTS)
            .tooltip("If enabled, allows editing the placement transform.\nA grid of numbers allow you to edit the 3x3 rotation matrix of the component being placed (same as in xml).\nYou can also increment (or hold Alt to decrement) using Numpad 1-9 (make sure NumLock is on).\nNumpad 0 resets the matrix.\n(You may have to rotate a component in-editor once before it works)")
            .config_key("placement_transform_editing")
            .detour(update_quaternion_detour, false)
            .detour(editor_destructor_detour, false)
            .detour(set_placing_component_detour, false)
            .detour(rebuild_body_meshes_detour, false)
            .injection(hook_ctrl_click_injection, false)
            .on_value_changed(|enabled| {
                PLACEMENT_EDITING_ENABLED.store(enabled, Ordering::Release);
                if !enabled {
                    clear_capture();
                    clear_rebuild_args();
                    PENDING_APPLY.store(false, Ordering::Release);
                    FORCE_UPDATE_NEXT_TICK.store(true, Ordering::Release);
                    DISABLE_NEXT_TICK.store(true, Ordering::Release);
                }
            })
            .build()?;

        Ok(Self {
            disable_quaternion_slerp: false,
            disable_quaternion_slerp_injection,
            safety_check_inject,
        })
    }

    fn uninit(&mut self) -> anyhow::Result<()> {
        self.reset_transform();
        clear_capture();
        clear_rebuild_args();
        PENDING_APPLY.store(false, Ordering::Release);
        self.disable_quaternion_slerp_injection.remove_injection();
        self.safety_check_inject.remove_injection();

        Ok(())
    }

    fn render_category(
        &mut self,
        ui: &hudhook::imgui::Ui,
        category: Option<&str>,
    ) -> anyhow::Result<()> {
        if category.is_none() {
            let component = EDITED_COMPONENT.load(Ordering::Acquire);
            let transform = unsafe { TRANSFORM };
            if !component.is_null() || transform.is_some() {
                ui.separator();
                ui.text(if !component.is_null() {
                    "Captured Component Transform"
                } else {
                    "Editor Placement Transform"
                });
                if ui.is_item_hovered() {
                    ui.tooltip_text(if !component.is_null() {
                        "These numbers represent the captured component's rotation matrix."
                    } else {
                        "These numbers represent the rotation matrix of the component being placed (same as in XML).\nYou can also increment (or hold Alt to decrement) using the Numpad (make sure NumLock is on).\nNumpad 0 resets the matrix."
                    });
                }

                let mut next = unsafe {
                    if !component.is_null() {
                        (*component).matrix
                    } else {
                        (*transform.unwrap_unchecked()).rotation_mat3i_cur
                    }
                };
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
                    #[allow(clippy::cast_precision_loss)]
                    unsafe {
                        if !component.is_null() {
                            (*component).matrix = next;
                            REFRESH_BODY_MESHES.store(true, Ordering::Release);
                        } else if let Some(tr) = transform {
                            (*tr).rotation_mat3i_cur = next;
                            (*tr).rotation_mat3i_prev = (*tr).rotation_mat3i_cur;
                            (*tr).rotation_mat3f_cur = next.map(|i| i as _);
                        }
                    }
                }

                if component.is_null() {
                    self.check_orthonormal(&next);
                }
            }
        }

        Ok(())
    }

    fn constant_render(&mut self, ui: &hudhook::imgui::Ui) -> anyhow::Result<()> {
        let mut update = |idx: usize, add: i32| {
            let component = EDITED_COMPONENT.load(Ordering::Acquire);
            if !component.is_null() {
                unsafe {
                    (*component).matrix[idx] =
                        (*component).matrix[idx].saturating_add(add);
                    REFRESH_BODY_MESHES.store(true, Ordering::Release);
                }
            } else if let Some(tr) = unsafe { TRANSFORM } {
                #[allow(clippy::cast_precision_loss)]
                unsafe {
                    (*tr).rotation_mat3i_cur[idx] =
                        (*tr).rotation_mat3i_cur[idx].saturating_add(add);
                    (*tr).rotation_mat3i_prev = (*tr).rotation_mat3i_cur;
                    (*tr).rotation_mat3f_cur = (*tr).rotation_mat3i_cur.map(|i| i as _);
                    self.check_orthonormal(&(*tr).rotation_mat3i_cur);
                }
            }
        };

        let add = if ui.is_key_down(Key::LeftAlt) { -1 } else { 1 };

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
            update(idx, add);
        } else if ui.is_key_pressed(Key::Keypad0) {
            let component = EDITED_COMPONENT.load(Ordering::Acquire);
            if !component.is_null() {
                unsafe {
                    (*component).matrix = [1, 0, 0, 0, 1, 0, 0, 0, 1];
                    REFRESH_BODY_MESHES.store(true, Ordering::Release);
                }
            } else {
                self.reset_transform();
            }
        }

        // Apply a matrix queued by a Shift+Ctrl+Click eyedrop, using the exact same
        // path as the numpad editing above (which correctly handles non-orthonormal /
        // stretched matrices). Only consume it once the placement transform exists.
        if PENDING_APPLY.load(Ordering::Acquire) {
            if let Some(tr) = unsafe { TRANSFORM } {
                #[allow(clippy::cast_precision_loss)]
                unsafe {
                    let m = PENDING_MATRIX;
                    (*tr).rotation_mat3i_cur = m;
                    (*tr).rotation_mat3i_prev = m;
                    self.check_orthonormal(&m);
                    // Refresh the quaternion so the placement ghost shows the copied
                    // rotation/mirror (the ghost's orientation is driven by it). This
                    // orthonormalises rotation_mat3f_cur, so for a non-orthonormal
                    // (stretched/mirrored) matrix restore it from the int matrix
                    // afterwards - exactly like update_quaternion_hook does.
                    Self::force_update_quaternion();
                    if !is_orthonormal(&m) {
                        (*tr).rotation_mat3f_cur = m.map(|i| i as _);
                    }
                }
                PENDING_APPLY.store(false, Ordering::Release);
            }
        }

        if let Some(tr) = unsafe { TRANSFORM } {
            unsafe {
                self.check_orthonormal(&(*tr).rotation_mat3i_cur);
            }
        }

        if FORCE_UPDATE_NEXT_TICK.load(Ordering::Acquire) {
            FORCE_UPDATE_NEXT_TICK.store(false, Ordering::Release);

            if let Some(tr) = unsafe { TRANSFORM } {
                #[allow(clippy::cast_precision_loss)]
                unsafe {
                    (*tr).rotation_mat3i_prev = (*tr).rotation_mat3i_cur;
                    (*tr).rotation_mat3f_cur = (*tr).rotation_mat3i_cur.map(|i| i as _);
                    self.check_orthonormal(&(*tr).rotation_mat3i_cur);
                }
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

        if REFRESH_BODY_MESHES.swap(false, Ordering::AcqRel) && !refresh_body_meshes() {
            REFRESH_BODY_MESHES.store(true, Ordering::Release);
        }

        SHIFT_HELD.store(ui.is_key_down(Key::LeftShift), Ordering::Release);

        Ok(())
    }
}

fn is_orthonormal(matrix: &[i32; 9]) -> bool {
    fn dot(a: &[i32], b: &[i32]) -> i32 {
        a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
    }

    fn magnitude_sq(v: &[i32]) -> i32 {
        dot(v, v)
    }

    fn det(matrix: &[i32; 9]) -> i32 {
        matrix[0] * (matrix[4] * matrix[8] - matrix[7] * matrix[5])
            - matrix[1] * (matrix[3] * matrix[8] - matrix[5] * matrix[6])
            + matrix[2] * (matrix[3] * matrix[7] - matrix[4] * matrix[6])
    }

    let col1 = [matrix[0], matrix[3], matrix[6]];
    let col2 = [matrix[1], matrix[4], matrix[7]];
    let col3 = [matrix[2], matrix[5], matrix[8]];

    let is_normalized =
        magnitude_sq(&col1) == 1 && magnitude_sq(&col2) == 1 && magnitude_sq(&col3) == 1;
    let is_orthogonal = dot(&col1, &col2) == 0 && dot(&col1, &col3) == 0 && dot(&col2, &col3) == 0;
    let is_det_positive = det(matrix) >= 0;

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
        clear_capture();
        let set_placing_component: SetPlacingComponentFn =
            SET_PLACING_COMPONENT_FN.unwrap_unchecked();
        set_placing_component(editor, *component_type);

        // If shift is held, queue the eyedropped block's transform matrix. It gets
        // applied to the placement in constant_render via the exact same path as
        // Placement Transform Editing (which is known to handle non-standard /
        // stretched matrices correctly), instead of poking the transform here where
        // the game's update_quaternion would orthonormalise it back to a unit block.
        if SHIFT_HELD.load(Ordering::Acquire)
            && SHIFT_COPY_ENABLED.load(Ordering::Acquire)
        {
            PENDING_MATRIX = (*component).matrix;
            PENDING_APPLY.store(true, Ordering::Release);

            // Mirror/flip isn't in the matrix - it's encoded as which "flip_type" variant the block uses
            // (component +0x58, which differs for a mirrored block). Copy that variant into the placement
            // (editor.placing_flip_type) so the ghost/placement is flipped to match.
            (*editor).placing_flip_type = (*component).flip_type;
        }/*  else if CTRL_CLICK_EDIT_ENABLED.load(Ordering::Acquire) {
            EDITED_COMPONENT.store(component, Ordering::Release);
        } */ //Disabled due to critically unstable. Tag: TransformCapture

        // RCX (= the component, used by the next game instruction) is restored by the
        // injection after the call, so we don't touch the stack frame here.
    }
}
