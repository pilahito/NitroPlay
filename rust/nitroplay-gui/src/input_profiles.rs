//! Declarative local game profiles. No scripts or game detection.
#![cfg(windows)]
use nitroplay_core::takion_proto::{btn, ControllerState};
use serde_json::{json, Value};
use std::collections::HashMap;
use tao::keyboard::KeyCode;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    None, Button(u32), L2, R2, LeftUp, LeftDown, LeftLeft, LeftRight,
    RightUp, RightDown, RightLeft, RightRight,
}

impl Action {
    fn parse(name: &str) -> Option<Self> {
        use Action::*;
        Some(match name {
            "none" => None,
            "cross" => Button(btn::CROSS),
            "circle" => Button(btn::CIRCLE),
            "square" => Button(btn::SQUARE),
            "triangle" => Button(btn::TRIANGLE),
            "l1" => Button(btn::L1), "r1" => Button(btn::R1),
            "l2" => L2, "r2" => R2,
            "l3" => Button(btn::L3), "r3" => Button(btn::R3),
            "options" => Button(btn::OPTIONS), "share" => Button(btn::SHARE),
            "touchpad" => Button(btn::TOUCHPAD), "ps" => Button(btn::PS),
            "dpad_up" => Button(btn::DPAD_UP), "dpad_down" => Button(btn::DPAD_DOWN),
            "dpad_left" => Button(btn::DPAD_LEFT), "dpad_right" => Button(btn::DPAD_RIGHT),
            "move_up" => LeftUp, "move_down" => LeftDown,
            "move_left" => LeftLeft, "move_right" => LeftRight,
            "look_up" => RightUp, "look_down" => RightDown,
            "look_left" => RightLeft, "look_right" => RightRight,
            _ => return Option::None,
        })
    }

    pub fn button(self, st: &mut ControllerState) {
        match self {
            Self::Button(bits) => st.buttons |= bits,
            Self::L2 => st.l2_state = 255,
            Self::R2 => st.r2_state = 255,
            _ => {}
        }
    }

    fn is_digital(self) -> bool {
        matches!(self, Self::None | Self::Button(_) | Self::L2 | Self::R2)
    }
}

fn key_code(name: &str) -> Option<KeyCode> {
    Some(match name {
        "KeyA" => KeyCode::KeyA,
        "KeyB" => KeyCode::KeyB,
        "KeyC" => KeyCode::KeyC,
        "KeyD" => KeyCode::KeyD,
        "KeyE" => KeyCode::KeyE,
        "KeyF" => KeyCode::KeyF,
        "KeyG" => KeyCode::KeyG,
        "KeyH" => KeyCode::KeyH,
        "KeyI" => KeyCode::KeyI,
        "KeyJ" => KeyCode::KeyJ,
        "KeyK" => KeyCode::KeyK,
        "KeyL" => KeyCode::KeyL,
        "KeyM" => KeyCode::KeyM,
        "KeyN" => KeyCode::KeyN,
        "KeyO" => KeyCode::KeyO,
        "KeyP" => KeyCode::KeyP,
        "KeyQ" => KeyCode::KeyQ,
        "KeyR" => KeyCode::KeyR,
        "KeyS" => KeyCode::KeyS,
        "KeyT" => KeyCode::KeyT,
        "KeyU" => KeyCode::KeyU,
        "KeyV" => KeyCode::KeyV,
        "KeyW" => KeyCode::KeyW,
        "KeyX" => KeyCode::KeyX,
        "KeyY" => KeyCode::KeyY,
        "KeyZ" => KeyCode::KeyZ,
        "Digit0" => KeyCode::Digit0,
        "Digit1" => KeyCode::Digit1,
        "Digit2" => KeyCode::Digit2,
        "Digit3" => KeyCode::Digit3,
        "Digit4" => KeyCode::Digit4,
        "Digit5" => KeyCode::Digit5,
        "Digit6" => KeyCode::Digit6,
        "Digit7" => KeyCode::Digit7,
        "Digit8" => KeyCode::Digit8,
        "Digit9" => KeyCode::Digit9,
        "Enter" => KeyCode::Enter,
        "Space" => KeyCode::Space,
        "Backspace" => KeyCode::Backspace,
        "Escape" => KeyCode::Escape,
        "Tab" => KeyCode::Tab,
        "Home" => KeyCode::Home,
        "ArrowUp" => KeyCode::ArrowUp,
        "ArrowDown" => KeyCode::ArrowDown,
        "ArrowLeft" => KeyCode::ArrowLeft,
        "ArrowRight" => KeyCode::ArrowRight,
        "BracketLeft" => KeyCode::BracketLeft,
        "BracketRight" => KeyCode::BracketRight,
        "ShiftLeft" => KeyCode::ShiftLeft,
        "ShiftRight" => KeyCode::ShiftRight,
        "ControlLeft" => KeyCode::ControlLeft,
        "ControlRight" => KeyCode::ControlRight,
        "AltLeft" => KeyCode::AltLeft,
        "AltRight" => KeyCode::AltRight,
        "CapsLock" => KeyCode::CapsLock,
        "Backquote" => KeyCode::Backquote,
        "Minus" => KeyCode::Minus,
        "Equal" => KeyCode::Equal,
        "Semicolon" => KeyCode::Semicolon,
        "Quote" => KeyCode::Quote,
        "Comma" => KeyCode::Comma,
        "Period" => KeyCode::Period,
        "Slash" => KeyCode::Slash,
        "Backslash" => KeyCode::Backslash,
        "Insert" => KeyCode::Insert,
        "Delete" => KeyCode::Delete,
        "PageUp" => KeyCode::PageUp,
        "PageDown" => KeyCode::PageDown,
        "End" => KeyCode::End,
        _ => return None,
    })
}

pub struct Profile {
    pub keys: HashMap<KeyCode, Action>,
    pub mouse_left: Action,
    pub mouse_right: Action,
    pub wheel_up: Action,
    pub wheel_down: Action,
    pub mouse_stick: bool,
    pub sensitivity: f64,
    pub invert_y: bool,
}

impl Profile {
    fn from_object(profile: &Value) -> Result<Self, String> {
        let obj = profile.as_object().ok_or("Perfil no válido.")?;
        if obj.keys().any(|k| !matches!(k.as_str(), "keys" | "mouse_left" | "mouse_right" | "wheel_up" | "wheel_down" | "mouse_stick" | "sensitivity" | "invert_y")) {
            return Err("El perfil contiene campos no admitidos.".into());
        }
        let mut keys = HashMap::new();
        for (code, action) in DEFAULT_KEYS {
            keys.insert(key_code(code).expect("known default key"), Action::parse(action).expect("known default action"));
        }
        if let Some(custom) = obj.get("keys") {
            let custom = custom.as_object().ok_or("keys debe ser un objeto.")?;
            for (name, value) in custom {
                let key = key_code(name).ok_or_else(|| format!("Tecla no admitida o reservada: {name}."))?;
                let action = value.as_str().and_then(Action::parse).ok_or_else(|| format!("Acción no válida para {name}."))?;
                keys.insert(key, action);
            }
        }
        let digital = |name, default| -> Result<Action, String> {
            match obj.get(name) {
                None => Ok(default),
                Some(v) => v.as_str().and_then(Action::parse).filter(|a| a.is_digital())
                    .ok_or_else(|| format!("{name} requiere un botón del mando o none.")),
            }
        };
        let boolean = |name, default| -> Result<bool, String> {
            match obj.get(name) {
                None => Ok(default),
                Some(v) => v.as_bool().ok_or_else(|| format!("{name} requiere true o false.")),
            }
        };
        let sensitivity = match obj.get("sensitivity") {
            None => 1.0,
            Some(v) => v.as_f64().filter(|n| (0.1..=4.0).contains(n)).ok_or("Sensibilidad entre 0.1 y 4.0.")?,
        };
        Ok(Self {
            keys,
            mouse_left: digital("mouse_left", Action::Button(btn::CROSS))?,
            mouse_right: digital("mouse_right", Action::None)?,
            wheel_up: digital("wheel_up", Action::None)?,
            wheel_down: digital("wheel_down", Action::None)?,
            mouse_stick: boolean("mouse_stick", true)?,
            sensitivity,
            invert_y: boolean("invert_y", false)?,
        })
    }
}

impl Default for Profile {
    fn default() -> Self {
        Self::from_object(&json!({})).expect("built-in input profile")
    }
}

const DEFAULT_KEYS: &[(&str, &str)] = &[
    ("KeyW", "move_up"), ("KeyS", "move_down"), ("KeyA", "move_left"), ("KeyD", "move_right"),
    ("KeyI", "look_up"), ("KeyK", "look_down"), ("KeyJ", "look_left"), ("KeyL", "look_right"),
    ("Enter", "cross"), ("Space", "cross"), ("Backspace", "circle"), ("KeyC", "circle"),
    ("Escape", "circle"), ("KeyQ", "square"), ("KeyE", "triangle"),
    ("ArrowUp", "dpad_up"), ("ArrowDown", "dpad_down"), ("ArrowLeft", "dpad_left"), ("ArrowRight", "dpad_right"),
    ("KeyZ", "l1"), ("BracketLeft", "l1"), ("KeyV", "r1"), ("BracketRight", "r1"),
    ("Digit1", "l2"), ("Digit3", "r2"), ("Tab", "options"), ("KeyM", "touchpad"),
    ("KeyN", "share"), ("KeyT", "touchpad"), ("Home", "ps"), ("KeyP", "ps"),
];

const CONFIG_KEY: &str = "input-profiles-v1";

pub fn default_document() -> Value {
    json!({"active":"General","profiles":{"General":{
        "keys": {"KeyW":"move_up","KeyA":"move_left","KeyS":"move_down","KeyD":"move_right",
                 "Tab":"options","KeyM":"touchpad"},
        "mouse_left":"cross","mouse_right":"none","wheel_up":"none","wheel_down":"none",
        "mouse_stick":true,"sensitivity":1.0,"invert_y":false
    }}})
}

fn validate(raw: &str) -> Result<Value, String> {
    if raw.len() > 32768 { return Err("El conjunto de perfiles es demasiado grande.".into()); }
    let val: Value = serde_json::from_str(raw).map_err(|_| "JSON no válido.".to_string())?;
    let obj = val.as_object().ok_or("El documento debe ser un objeto.")?;
    if obj.len() != 2 { return Err("El documento necesita solo active y profiles.".into()); }
    let active = val["active"].as_str().ok_or("Falta el perfil activo.")?;
    let profiles = val["profiles"].as_object().ok_or("Falta el objeto profiles.")?;
    if profiles.is_empty() || profiles.len() > 20 || !profiles.contains_key(active) {
        return Err("Necesitas un perfil activo existente y entre 1 y 20 perfiles.".into());
    }
    for (name, profile) in profiles {
        if name.trim().is_empty() || name.len() > 80 || name.chars().any(|c| c.is_control()) {
            return Err("Nombre de perfil no válido.".into());
        }
        Profile::from_object(profile)?;
    }
    Ok(val)
}

pub fn document() -> Value {
    crate::get_key(CONFIG_KEY).and_then(|raw| validate(&raw).ok()).unwrap_or_else(default_document)
}

pub fn save(raw: &str) -> Result<Value, String> {
    let val = validate(raw)?;
    let compact = val.to_string();
    crate::set_key(CONFIG_KEY, &compact);
    if crate::get_key(CONFIG_KEY).as_deref() != Some(compact.as_str()) {
        return Err("No se pudo guardar el perfil en la configuración local.".into());
    }
    Ok(val)
}

pub fn active() -> Profile {
    let doc = document();
    doc["active"].as_str().and_then(|name| Profile::from_object(&doc["profiles"][name]).ok()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn user_keys_and_wheel_are_declarative() {
        let edited = r#"{"active":"Juego","profiles":{"Juego":{"keys":{"Tab":"touchpad","KeyM":"options","KeyW":"none"},"mouse_left":"triangle","wheel_up":"l1"}}}"#;
        let document = validate(edited).unwrap();
        let profile = Profile::from_object(&document["profiles"]["Juego"]).unwrap();
        assert_eq!(profile.keys[&KeyCode::Tab], Action::Button(btn::TOUCHPAD));
        assert_eq!(profile.keys[&KeyCode::KeyM], Action::Button(btn::OPTIONS));
        assert_eq!(profile.keys[&KeyCode::KeyW], Action::None);
        assert_eq!(profile.mouse_left, Action::Button(btn::TRIANGLE));
        assert_eq!(profile.wheel_up, Action::Button(btn::L1));
        assert_eq!(profile.keys[&KeyCode::KeyA], Action::LeftLeft);
    }
    #[test]
    fn refuses_reserved_hotkeys_and_non_button_wheel() {
        assert!(validate(r#"{"active":"Juego","profiles":{"Juego":{"keys":{"F3":"ps"}}}}"#).is_err());
        assert!(validate(r#"{"active":"Juego","profiles":{"Juego":{"wheel_up":"move_up"}}}"#).is_err());
        assert!(validate(r#"{"active":"Juego","profiles":{"Otro":{}}}"#).is_err());
        assert!(validate(&default_document().to_string()).is_ok());
    }
}
