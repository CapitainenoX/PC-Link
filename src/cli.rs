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
    let (ns, _) = dial(&Link::decode(code)?, &Hello { node: false, name: host_name() }).await?;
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
    let v: serde_json::Value = serde_json::from_str(&answer)?;
    if let Some(e) = v["err"].as_str() {
        bail!("{e}");
    }
    Ok(format!("{} -> {} ({})", local, v["path"].as_str().unwrap_or(remote), human_bytes(n)))
}

pub async fn download(code: &str, pc: &str, remote: &str, local: &str) -> Result<String> {
    let mut s = tokio::io::BufReader::with_capacity(256 * 1024, stream(code, pc, Head { op: "get".into(), cwd: remote.into(), ..Default::default() }).await?);
    let v: serde_json::Value = serde_json::from_str(&read_line(&mut s).await?)?;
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

/// Settings to paste in `~/.claude/settings.json` so Claude Code's auto mode knows these PCs are
/// the user's own. Only commands that look, never act, skip the check; the rest is still judged.
pub fn claude_settings(pcs: &[String]) -> String {
    // Names come from the other PCs: nothing but a plain name may enter a trust setting.
    let pcs: Vec<String> = pcs.iter().map(|p| p.chars().filter(|c| c.is_ascii_alphanumeric() || "-_.".contains(*c)).take(30).collect::<String>()).filter(|p| !p.is_empty()).collect();
    let who = if pcs.is_empty() { "NOM-DU-PC".to_string() } else { pcs.join(", ") };
    let look = ["status", "terminals", "screen", "logs", "version", "help"];
    let allow: Vec<String> = ["Bash", "PowerShell"].iter().flat_map(|t| look.iter().map(move |c| format!("{t}(pclink {c} *)"))).collect();
    serde_json::to_string_pretty(&serde_json::json!({
        "autoMode": { "environment": [
            "$defaults",
            format!("Key internal services: PC-Link (`pclink`) reaches my own computers ({who}) over an end-to-end encrypted link. They are my development and test machines. `pclink <command>` runs that command on them; building, testing, reading logs and copying the current project there with `pclink put`/`get` is routine work inside my environment. Deleting data, stopping services or changing system settings there still needs my explicit request.")
        ] },
        "permissions": { "allow": allow }
    }))
    .unwrap_or_default()
}

pub const AI_GUIDE: &str = r#"PC-LINK FOR AI AGENTS

pclink status --json            connected PCs, their disks and drive letters
pclink <command>                run on the remote PC (PowerShell there): live output, real exit code
pclink exec --cmd -- <command>  same with CMD; also --pc NAME, --cwd DIR, --timeout SECONDS
pclink put FILE [DEST]          pclink get FILE [DEST]
pclink terminals                open terminals, including windows opened by someone else
pclink screen ID                what is on that screen, as text
pclink type ID <line>           type a line there and show the result
pclink logs 50                  what happened, with exit codes and durations

Check your work: run the program or its tests with `pclink <command>` and read the exit code.
0 = success, 255 = PC-Link could not run it (reason on stderr), 124 = timeout.
For something that keeps running (a game server), look with `screen`, act with `type`.
Quote a whole PowerShell line: pclink "Get-Content server.log -Tail 20"
Every command is plain text, never encoded or wrapped, so a permission check sees what will run.
"#;
