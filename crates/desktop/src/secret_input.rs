use gpui_kit::assets::IconName;
use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::Sizable as _;
use gpui_kit::gpui::{App, Entity};

fn visibility_icon(masked: bool) -> IconName {
    if masked {
        IconName::EyeOff
    } else {
        IconName::Eye
    }
}

pub fn secret_input(state: &Entity<InputState>, toggle_id: &'static str, cx: &App) -> Input {
    let masked = state.read(cx).presentation().is_masked();
    let action = if masked {
        "显示密码"
    } else {
        "隐藏密码"
    };
    Input::new(state).suffix(
        Button::new(toggle_id)
            .icon(visibility_icon(masked))
            .xsmall()
            .text()
            .tab_stop(false)
            .accessibility_label(action)
            .on_click({
                let state = state.clone();
                move |_, window, cx| state.update(cx, |state, cx| state.toggle_masked(window, cx))
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::visibility_icon;
    use gpui_kit::assets::IconName;

    #[test]
    fn password_icon_describes_current_visibility() {
        assert_eq!(visibility_icon(true), IconName::EyeOff);
        assert_eq!(visibility_icon(false), IconName::Eye);
    }
}
