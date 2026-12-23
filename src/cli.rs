//! Commands that reach a remote PC: run a program, copy a file.

use crate::agent;
use crate::common::*;
use crate::transport::*;
use anyhow::{Context, Result, bail};
use std::io::{IsTerminal, Write};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Through the agent (instant), or straight to `code` for a one-off call from a script.
pub async fn stream(code: &str, pc: &str, mut h: Head) -> Result<BoxIo> {
    if code.is_empty() {
        return agent::open(pc, h).await;
    }
    let (ns, _) = dial(&Link::decode(code)?, &Hello { node: false, name: host_name(), ..Default::default() }).await?;
    h.to = pc.into();
    Ok(Box::new(Mux::new(ns, true, |_| {}).open(&h).await?))
}

/// Console output that never breaks on odd bytes; pipes receive the bytes untouched.
fn put(o: &mut dyn Write, tty: bool, b: &[u8]) {
    let _ = if tty { o.write_all(String::from_utf8_lossy(b).as_bytes()) } else { o.write_all(b) };
    let _ = o.flush();
}

/// Run a command there, stream its output here, return its exit code.
pub async fn exec(code: &str, pc: &str, h: Head, timeout: u64) -> Result<i32> {
    let s = stream(code, pc, h).await?;
    let (rd, mut wr) = tokio::io::split(s);
    if !std::io::stdin().is_terminal() {
        tokio::spawn(async move {
            let mut i = tokio::io::stdin();
            let mut b = vec![0u8; 32 * 1024];
            while let Ok(n) = i.read(&mut b).await {
                if n == 0 || write_frame(&mut wr, T_IN, &b[..n]).await.is_err() {
                    break;
                }
            }
            let _ = write_frame(&mut wr, T_EOF, &[]).await;
            std::future::pending::<()>().await; // closing our side would mean "stop the command"
        });
    } else {
        write_frame(&mut wr, T_EOF, &[]).await?;
        std::mem::forget(wr);
    }
    let (ot, et) = (std::io::stdout().is_terminal(), std::io::stderr().is_terminal());
    let mut f = frames(rd);
    let run = async {
        while let Some((t, d)) = f.recv().await {
            match t {
                T_OUT => put(&mut std::io::stdout(), ot, &d),
                T_ERR => put(&mut std::io::stderr(), et, &d),
                T_EXIT => return Ok(i32::from_le_bytes(d.try_into().unwrap_or([255, 255, 255, 255]))),
                T_FAIL => bail!("{}", String::from_utf8_lossy(&d)),
                _ => {}
            }
        }
        bail!("connexion coupée pendant la commande")
    };
    if timeout == 0 {
        return run.await;
    }
    match tokio::time::timeout(Duration::from_secs(timeout), run).await {
        Ok(r) => r,
        Err(_) => {
            eprintln!("arrêté : plus de {timeout} s");
            Ok(124)
        }
    }
}

pub async fn upload(code: &str, pc: &str, local: &str, remote: &str) -> Result<String> {
    let mut f = tokio::fs::File::open(local).await.with_context(|| local.to_string())?;
    let n = f.metadata().await?.len();
    let s = stream(code, pc, Head { op: "put".into(), cwd: remote.into(), id: n, ..Default::default() }).await?;
    let (mut rd, mut wr) = tokio::io::split(s);
    let send = async {
        let mut b = vec![0; 256 * 1024];
        loop {
            let k = f.read(&mut b).await?;
            if k == 0 {
                break;
            }
            wr.write_all(&b[..k]).await?;
        }
        wr.flush().await?;
        std::future::pending::<Result<()>>().await // the answer decides
    };
    // A refusal (no room, bad path) comes before the end: stop sending then.
    let answer = tokio::select! {
        a = read_line(&mut rd) => a?,
        e = send => { e?; unreachable!() }
    };
    let v = parse(&answer)?;
    if let Some(e) = v["err"].as_str() {
        bail!("{e}");
    }
    Ok(format!("{} -> {} ({})", local, v["path"].as_str().unwrap_or(remote), human_bytes(n)))
}

pub async fn download(code: &str, pc: &str, remote: &str, local: &str) -> Result<String> {
    let mut s = tokio::io::BufReader::with_capacity(256 * 1024, stream(code, pc, Head { op: "get".into(), cwd: remote.into(), ..Default::default() }).await?);
    let v = parse(&read_line(&mut s).await?)?;
    if let Some(e) = v["err"].as_str() {
        bail!("{e}");
    }
    let n = v["size"].as_u64().unwrap_or(0);
    let mut dst = std::path::PathBuf::from(local);
    if dst.is_dir() {
        dst.push(remote.rsplit(['\\', '/']).next().unwrap_or("fichier"));
    }
    let part = std::path::PathBuf::from(format!("{}.pclink-part", dst.display()));
    let mut f = tokio::fs::File::create(&part).await?;
    let k = tokio::io::copy_buf(&mut s, &mut f).await?;
    f.flush().await?;
    drop(f);
    if k != n {
        let _ = std::fs::remove_file(&part);
        bail!("copie interrompue");
    }
    std::fs::rename(&part, &dst)?;
    Ok(format!("{remote} -> {} ({})", dst.display(), human_bytes(n)))
}

/// Every terminal open on the connected PCs: (PC, terminal).
pub async fn terminals(code: &str) -> Result<Vec<(String, Term)>> {
    let pcs: Vec<Pc> = if code.is_empty() {
        agent::ensure().await?;
        let t = std::time::Instant::now();
        loop {
            let s = agent::state().await;
            if s.links.iter().any(|l| l.on && !l.online) && t.elapsed() < Duration::from_secs(15) {
                tokio::time::sleep(Duration::from_millis(60)).await;
                continue;
            }
            break s.links.into_iter().filter(|l| l.online).flat_map(|l| l.pcs).collect();
        }
    } else {
        serde_json::from_value(ask(stream(code, "", Head { op: "pcs".into(), ..Default::default() }).await?).await?)?
    };
    Ok(pcs.into_iter().flat_map(|p| p.terms.into_iter().map(move |t| (p.name.clone(), t))).collect())
}

/// Text on a terminal's screen, after typing `line` in it if given.
pub async fn screen(code: &str, pc: &str, id: u64, line: Option<String>) -> Result<String> {
    let pc = if pc.is_empty() { terminals(code).await?.into_iter().find(|t| t.1.id == id).map(|t| t.0).context("ce terminal n'existe plus")? } else { pc.into() };
    let s = stream(code, &pc, Head { op: "pty".into(), id, cols: 120, rows: 30, ..Default::default() }).await?;
    let (rd, mut wr) = tokio::io::split(s);
    let mut f = frames(rd);
    let mut p = crate::ui::term::new_parser(30, 120);
    let mut typed = line;
    // Read until the screen has been quiet for a moment.
    let mut quiet = Duration::from_millis(1500);
    loop {
        match tokio::time::timeout(quiet, f.recv()).await {
            Ok(Some((T_META, d))) => {
                let v: serde_json::Value = serde_json::from_slice(&d)?;
                p = crate::ui::term::new_parser(v["rows"].as_u64().unwrap_or(30) as u16, v["cols"].as_u64().unwrap_or(120) as u16);
            }
            Ok(Some((T_OUT, d))) => {
                p.process(&d);
                quiet = Duration::from_millis(if typed.is_some() { 120 } else { 350 });
            }
            Ok(Some((T_FAIL, d))) => bail!("{}", String::from_utf8_lossy(&d)),
            Ok(Some((T_EXIT, _))) | Ok(None) if typed.is_some() => bail!("ce terminal s'est fermé avant la saisie : rien n'a été tapé"),
            Ok(Some((T_EXIT, _))) | Ok(None) => break,
            Ok(Some(_)) => {}
            Err(_) => match typed.take() {
                Some(l) => {
                    write_frame(&mut wr, T_IN, format!("{l}\r").as_bytes()).await?;
                    quiet = Duration::from_millis(1500);
                }
                None => break,
            },
        }
    }
    Ok(p.screen().contents().trim_end().to_string())
}

/// What to do with a file or a folder of a mounted drive: a terminal of its PC, in its folder, that runs it.
pub async fn start(path: &str) -> Result<crate::ui::shell::Start> {
    let p = std::path::absolute(path)?;
    let full = p.to_string_lossy().to_string();
    let letter = full.chars().next().map(|c| c.to_ascii_uppercase()).filter(|_| full[1..].starts_with(":\\")).context("ce fichier n'est pas sur un disque PC-Link")?;
    agent::ensure().await?;
    let mut n = 0;
    let (pc, os) = loop {
        let s = agent::state().await;
        if let Some((l, d)) = s.links.iter().find_map(|l| Some((l, l.drives.iter().find(|d| d.letter == Some(letter))?))) {
            if let Some(p) = l.pcs.iter().find(|p| l.online && p.name == d.pc) {
                if !p.terminal {
                    bail!("{} ne partage que ses fichiers : active « Terminal » dans son partage pour y exécuter des programmes", p.name);
                }
                break (p.name.clone(), p.os.clone());
            }
        } else if n > 8 && s.links.iter().all(|l| l.online || !l.on) {
            // Everyone is there, and the drives had time to come: it is not one of them.
            bail!("{letter}: n'est pas un disque PC-Link");
        }
        n += 1;
        if n > 60 {
            bail!("{letter}: n'est pas un disque PC-Link, ou son PC ne répond pas");
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    };
    let windows = os.contains("Windows");
    if p.is_dir() {
        return Ok(crate::ui::shell::Start { pc, folder: full, ..Default::default() });
    }
    let name = p.file_name().context("quel fichier ?")?.to_string_lossy().to_string();
    let folder = p.parent().context("dossier")?.to_string_lossy().to_string();
    Ok(crate::ui::shell::Start { pc, shell: if windows { "cmd".into() } else { String::new() }, folder, line: run_line(&name, windows)? })
}

/// The line that runs `name` from its own folder.
fn run_line(name: &str, windows: bool) -> Result<String> {
    // It will be typed: nothing in the name may end the quotes, press a key or be replaced by CMD.
    if name.chars().any(|c| c.is_control() || if windows { matches!(c, '"' | '%') } else { c == '\'' }) {
        bail!("le nom « {} » contient un caractère qui empêche de l'exécuter : renomme-le", name.replace(char::is_control, ""));
    }
    // "./": some PCs are set not to look for programs in the current folder.
    let q = if windows { format!("\".\\{name}\"") } else { format!("'./{name}'") };
    let ext = name.rsplit_once('.').map(|e| e.1.to_ascii_lowercase()).unwrap_or_default();
    Ok(match (ext.as_str(), windows) {
        ("ps1", true) => format!("powershell -NoProfile -ExecutionPolicy Bypass -File {q}"),
        ("jar", _) => format!("java -jar {q}"),
        ("py", true) => format!("python {q}"),
        ("py", false) => format!("python3 {q}"),
        _ => q,
    })
}

#[cfg(test)]
mod tests {
    use super::run_line;
    #[test]
    fn a_file_name_is_typed_as_a_name_only() {
        let w = |n: &str| run_line(n, true).ok();
        assert_eq!(w("start.bat").unwrap(), r#"".\start.bat""#);
        assert_eq!(w("a & calc.bat").unwrap(), r#"".\a & calc.bat""#);
        assert_eq!(w("l'été.BAT").unwrap(), r#"".\l'été.BAT""#);
        assert_eq!(w("serveur 1.jar").unwrap(), r#"java -jar ".\serveur 1.jar""#);
        assert!(w("x.PS1").unwrap().ends_with(r#"-File ".\x.PS1""#));
        for bad in ["a\rcalc.bat", "a\u{1b}.bat", "%COMSPEC%.bat", "a\".bat"] {
            assert!(w(bad).is_none(), "{bad:?}");
        }
        assert_eq!(run_line("go.sh", false).unwrap(), "'./go.sh'");
        assert!(run_line("a';calc;'.sh", false).is_err());
    }
}
