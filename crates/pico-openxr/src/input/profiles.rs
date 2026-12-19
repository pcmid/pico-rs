use super::types::{
    AnalogAxisKind, BindingSource, HandSide, InteractionProfileKind, PoseTarget, TopLevelUser,
    controller_buttons,
};

/// 按指定 Profile 严格解析绑定路径并返回其对应的底层输入/输出源。
pub fn resolve_profile_binding_path(
    profile: InteractionProfileKind,
    binding_path: &str,
) -> Option<(TopLevelUser, BindingSource)> {
    if profile == InteractionProfileKind::ExtEyeGaze {
        return if binding_path == "/user/eyes_ext/input/gaze_ext/pose" {
            Some((
                TopLevelUser::EyesExt,
                BindingSource::Pose(PoseTarget::EyeGaze),
            ))
        } else {
            None
        };
    }

    let (top_user, side, sub) = if let Some(rest) = binding_path.strip_prefix("/user/hand/left") {
        (TopLevelUser::LeftHand, HandSide::Left, rest)
    } else {
        let rest = binding_path.strip_prefix("/user/hand/right")?;
        (TopLevelUser::RightHand, HandSide::Right, rest)
    };

    let source = match profile {
        InteractionProfileKind::KhrSimple => resolve_khr_simple(side, sub),
        InteractionProfileKind::Pico4Controller | InteractionProfileKind::PicoNeo3Controller => {
            resolve_pico_controller(side, sub)
        }
        InteractionProfileKind::OculusTouch => resolve_oculus_touch(side, sub),
        InteractionProfileKind::ValveIndex => resolve_valve_index(side, sub),
        InteractionProfileKind::HtcVive => resolve_htc_vive(side, sub),
        InteractionProfileKind::MicrosoftMotion => resolve_microsoft_motion(side, sub),
        InteractionProfileKind::ExtEyeGaze => None,
    }?;

    Some((top_user, source))
}

fn resolve_common_pose_or_haptic(side: HandSide, sub: &str) -> Option<BindingSource> {
    match sub {
        "/input/grip/pose" => Some(BindingSource::Pose(PoseTarget::ControllerGrip(side))),
        "/input/aim/pose" => Some(BindingSource::Pose(PoseTarget::ControllerAim(side))),
        "/output/haptic" => Some(BindingSource::Haptic(side)),
        _ => None,
    }
}

fn resolve_khr_simple(side: HandSide, sub: &str) -> Option<BindingSource> {
    if let Some(common) = resolve_common_pose_or_haptic(side, sub) {
        return Some(common);
    }
    match sub {
        "/input/select/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRIGGER,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Trigger),
        }),
        "/input/menu/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::MENU,
            touched: false,
            fallback_analog: None,
        }),
        _ => None,
    }
}

fn resolve_pico_controller(side: HandSide, sub: &str) -> Option<BindingSource> {
    resolve_touch_style_controller(side, sub, true)
}

fn resolve_oculus_touch(side: HandSide, sub: &str) -> Option<BindingSource> {
    resolve_touch_style_controller(side, sub, false)
}

fn resolve_touch_style_controller(
    side: HandSide,
    sub: &str,
    is_pico: bool,
) -> Option<BindingSource> {
    if let Some(common) = resolve_common_pose_or_haptic(side, sub) {
        return Some(common);
    }
    match (side, sub) {
        (HandSide::Left, "/input/x/click") | (HandSide::Right, "/input/a/click") => {
            Some(BindingSource::Boolean {
                side,
                bit_mask: controller_buttons::A_OR_X,
                touched: false,
                fallback_analog: None,
            })
        }
        (HandSide::Left, "/input/x/touch") | (HandSide::Right, "/input/a/touch") => {
            Some(BindingSource::Boolean {
                side,
                bit_mask: controller_buttons::A_OR_X,
                touched: true,
                fallback_analog: None,
            })
        }
        (HandSide::Left, "/input/y/click") | (HandSide::Right, "/input/b/click") => {
            Some(BindingSource::Boolean {
                side,
                bit_mask: controller_buttons::B_OR_Y,
                touched: false,
                fallback_analog: None,
            })
        }
        (HandSide::Left, "/input/y/touch") | (HandSide::Right, "/input/b/touch") => {
            Some(BindingSource::Boolean {
                side,
                bit_mask: controller_buttons::B_OR_Y,
                touched: true,
                fallback_analog: None,
            })
        }
        (HandSide::Left, "/input/menu/click") => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::MENU,
            touched: false,
            fallback_analog: None,
        }),
        (s, "/input/system/click") if is_pico || s == HandSide::Right => {
            Some(BindingSource::Boolean {
                side,
                bit_mask: controller_buttons::SYSTEM,
                touched: false,
                fallback_analog: None,
            })
        }
        (_, "/input/squeeze/click") if is_pico => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::GRIP,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Grip),
        }),
        (_, "/input/squeeze/value") => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::Grip,
            fallback_button_mask: controller_buttons::GRIP,
        }),
        (_, "/input/trigger/click") if is_pico => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRIGGER,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Trigger),
        }),
        (_, "/input/trigger/value") => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::Trigger,
            fallback_button_mask: controller_buttons::TRIGGER,
        }),
        (_, "/input/trigger/touch") => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRIGGER,
            touched: true,
            fallback_analog: None,
        }),
        (_, "/input/thumbstick") => Some(BindingSource::Vector2 { side }),
        (_, "/input/thumbstick/x") => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickX,
            fallback_button_mask: 0,
        }),
        (_, "/input/thumbstick/y") => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickY,
            fallback_button_mask: 0,
        }),
        (_, "/input/thumbstick/click") => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::THUMBSTICK,
            touched: false,
            fallback_analog: None,
        }),
        (_, "/input/thumbstick/touch") => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::THUMBSTICK,
            touched: true,
            fallback_analog: None,
        }),
        (_, "/input/thumbrest/touch") => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::THUMBREST,
            touched: true,
            fallback_analog: None,
        }),
        _ => None,
    }
}

fn resolve_valve_index(side: HandSide, sub: &str) -> Option<BindingSource> {
    if let Some(common) = resolve_common_pose_or_haptic(side, sub) {
        return Some(common);
    }
    match sub {
        "/input/system/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::SYSTEM,
            touched: false,
            fallback_analog: None,
        }),
        "/input/system/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::SYSTEM,
            touched: true,
            fallback_analog: None,
        }),
        "/input/a/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::A_OR_X,
            touched: false,
            fallback_analog: None,
        }),
        "/input/a/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::A_OR_X,
            touched: true,
            fallback_analog: None,
        }),
        "/input/b/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::B_OR_Y,
            touched: false,
            fallback_analog: None,
        }),
        "/input/b/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::B_OR_Y,
            touched: true,
            fallback_analog: None,
        }),
        "/input/squeeze/value" | "/input/squeeze/force" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::Grip,
            fallback_button_mask: controller_buttons::GRIP,
        }),
        "/input/trigger/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRIGGER,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Trigger),
        }),
        "/input/trigger/value" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::Trigger,
            fallback_button_mask: controller_buttons::TRIGGER,
        }),
        "/input/trigger/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRIGGER,
            touched: true,
            fallback_analog: None,
        }),
        "/input/thumbstick" => Some(BindingSource::Vector2 { side }),
        "/input/thumbstick/x" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickX,
            fallback_button_mask: 0,
        }),
        "/input/thumbstick/y" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickY,
            fallback_button_mask: 0,
        }),
        "/input/thumbstick/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::THUMBSTICK,
            touched: false,
            fallback_analog: None,
        }),
        "/input/thumbstick/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::THUMBSTICK,
            touched: true,
            fallback_analog: None,
        }),
        "/input/trackpad" => Some(BindingSource::Vector2 { side }),
        "/input/trackpad/x" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickX,
            fallback_button_mask: 0,
        }),
        "/input/trackpad/y" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickY,
            fallback_button_mask: 0,
        }),
        "/input/trackpad/force" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRACKPAD,
            touched: false,
            fallback_analog: None,
        }),
        "/input/trackpad/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRACKPAD,
            touched: true,
            fallback_analog: None,
        }),
        _ => None,
    }
}

fn resolve_htc_vive(side: HandSide, sub: &str) -> Option<BindingSource> {
    if let Some(common) = resolve_common_pose_or_haptic(side, sub) {
        return Some(common);
    }
    match sub {
        "/input/system/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::SYSTEM,
            touched: false,
            fallback_analog: None,
        }),
        "/input/squeeze/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::GRIP,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Grip),
        }),
        "/input/menu/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::MENU,
            touched: false,
            fallback_analog: None,
        }),
        "/input/trigger/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRIGGER,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Trigger),
        }),
        "/input/trigger/value" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::Trigger,
            fallback_button_mask: controller_buttons::TRIGGER,
        }),
        "/input/trackpad" => Some(BindingSource::Vector2 { side }),
        "/input/trackpad/x" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickX,
            fallback_button_mask: 0,
        }),
        "/input/trackpad/y" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickY,
            fallback_button_mask: 0,
        }),
        "/input/trackpad/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRACKPAD | controller_buttons::THUMBSTICK,
            touched: false,
            fallback_analog: None,
        }),
        "/input/trackpad/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRACKPAD | controller_buttons::THUMBSTICK,
            touched: true,
            fallback_analog: None,
        }),
        _ => None,
    }
}

fn resolve_microsoft_motion(side: HandSide, sub: &str) -> Option<BindingSource> {
    if let Some(common) = resolve_common_pose_or_haptic(side, sub) {
        return Some(common);
    }
    match sub {
        "/input/menu/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::MENU,
            touched: false,
            fallback_analog: None,
        }),
        "/input/squeeze/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::GRIP,
            touched: false,
            fallback_analog: Some(AnalogAxisKind::Grip),
        }),
        "/input/trigger/value" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::Trigger,
            fallback_button_mask: controller_buttons::TRIGGER,
        }),
        "/input/thumbstick" => Some(BindingSource::Vector2 { side }),
        "/input/thumbstick/x" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickX,
            fallback_button_mask: 0,
        }),
        "/input/thumbstick/y" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickY,
            fallback_button_mask: 0,
        }),
        "/input/thumbstick/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::THUMBSTICK,
            touched: false,
            fallback_analog: None,
        }),
        "/input/trackpad" => Some(BindingSource::Vector2 { side }),
        "/input/trackpad/x" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickX,
            fallback_button_mask: 0,
        }),
        "/input/trackpad/y" => Some(BindingSource::Float {
            side,
            axis: AnalogAxisKind::ThumbstickY,
            fallback_button_mask: 0,
        }),
        "/input/trackpad/click" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRACKPAD,
            touched: false,
            fallback_analog: None,
        }),
        "/input/trackpad/touch" => Some(BindingSource::Boolean {
            side,
            bit_mask: controller_buttons::TRACKPAD,
            touched: true,
            fallback_analog: None,
        }),
        _ => None,
    }
}
