//! The messages of this program in the languages of Flint, word for word as Flint's own core
//! says them: Flint counts failures by their words.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lang {
    #[default]
    En,
    Ru,
}

impl Lang {
    pub fn of(name: &str) -> Lang {
        if name == "ru" { Lang::Ru } else { Lang::En }
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Say {
    #[error("the core refused the config: {0}")]
    ConfigRefused(String),
    #[error("the core refused the server: {0}")]
    ServerRefused(String),
    #[error("no answer in {0} ms")]
    NoAnswer(u64),
    #[error("the service did not say the address (status {0})")]
    NoAddress(u16),
    #[error("the connection is gone already")]
    ConnectionGone,
    #[error("{0}")]
    Other(String),
}

impl Say {
    pub fn text(&self, lang: Lang) -> String {
        if lang == Lang::En {
            return self.to_string();
        }
        match self {
            Say::ConfigRefused(why) => format!("ядро не приняло конфигурацию: {why}"),
            Say::ServerRefused(why) => format!("ядро не приняло сервер: {why}"),
            Say::NoAnswer(ms) => format!("нет ответа за {ms} мс"),
            Say::NoAddress(status) => format!("сервис не сообщил адрес (код {status})"),
            Say::ConnectionGone => "соединение уже закрыто".to_owned(),
            Say::Other(text) => text.clone(),
        }
    }
}
