use anyhow::{Context, Result, bail};
use apple_screen_sharing::rfb::srp::{DEFAULT_ITERATIONS, VerifierRecord};
use demand::Input;
use std::path::{Path, PathBuf};

#[derive(clap::Args)]
pub struct PasswordArgs {
    #[arg(long)]
    pub user: Option<String>,
    #[arg(long)]
    pub password_file: Option<PathBuf>,
    #[arg(long)]
    pub srp_file: PathBuf,
    #[arg(long, default_value_t = DEFAULT_ITERATIONS)]
    pub iterations: u32,
}

pub fn set_password(args: PasswordArgs) -> Result<()> {
    let user = match args.user {
        Some(user) => user,
        None => std::env::var("USER").context("USER not set; pass --user")?,
    };
    let password = read_password(args.password_file.as_deref())?;
    VerifierRecord::generate(&user, &password, args.iterations).save(&args.srp_file)?;
    println!("Saved verifier for {user} in {}", args.srp_file.display());
    Ok(())
}

fn read_password(path: Option<&Path>) -> Result<Vec<u8>> {
    let Some(p) = path else {
        return prompt_password("Screen Sharing asks for this when you connect");
    };
    let raw = std::fs::read(p).with_context(|| format!("reading {}", p.display()))?;
    let end = raw
        .iter()
        .rposition(|&b| b != b'\n' && b != b'\r')
        .map_or(0, |i| i + 1);
    if end == 0 {
        bail!("empty password");
    }
    Ok(raw[..end].to_vec())
}

fn prompt_password(description: &str) -> Result<Vec<u8>> {
    loop {
        let a = Input::new("Password")
            .description(description)
            .password(true)
            .validation(|s| {
                if s.is_empty() {
                    Err("Enter a password")
                } else {
                    Ok(())
                }
            })
            .run()?;
        let b = Input::new("Confirm password").password(true).run()?;
        if a == b {
            return Ok(a.into_bytes());
        }
        eprintln!("Passwords did not match; try again");
    }
}
