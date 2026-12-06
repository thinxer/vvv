// Modified for vvv from WayShare. SPDX-License-Identifier: Apache-2.0
use subtle::ConstantTimeEq;

pub trait Authenticator: Send + Sync {
    fn verify(&self, username: &str, password: &[u8]) -> bool;
}

pub struct StaticPassword {
    username: String,
    password: Vec<u8>,
}

impl StaticPassword {
    pub fn new(username: impl Into<String>, password: impl Into<Vec<u8>>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
        }
    }
}

impl Authenticator for StaticPassword {
    fn verify(&self, username: &str, password: &[u8]) -> bool {
        let user_ok = username.as_bytes().ct_eq(self.username.as_bytes());
        let pass_ok = password.ct_eq(&self.password);
        (user_ok & pass_ok).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_password() {
        let a = StaticPassword::new("wes", "hunter2");
        assert!(a.verify("wes", b"hunter2"));
        assert!(!a.verify("wes", b"hunter3"));
        assert!(!a.verify("bob", b"hunter2"));
        assert!(!a.verify("wes", b""));
    }
}
