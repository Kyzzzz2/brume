use crate::engine::Res;

const REPO: Option<&str> = option_env!("GITHUB_REPOSITORY");

fn get(url: &str) -> Res<ureq::http::Response<ureq::Body>> {
    Ok(ureq::get(url).header("User-Agent", "brume").call()?)
}

pub fn check() -> Option<(String, String)> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", REPO?);
    let v: serde_json::Value = get(&url).ok()?.body_mut().read_json().ok()?;
    let tag = v["tag_name"].as_str()?.trim_start_matches('v');
    let num = |s: &str| s.split('.').map(|n| n.parse().unwrap_or(0)).collect::<Vec<u32>>();
    if num(tag) <= num(env!("CARGO_PKG_VERSION")) { return None; }
    let asset = v["assets"].as_array()?.iter().find(|a| a["name"] == "brume.exe")?;
    Some((tag.to_owned(), asset["browser_download_url"].as_str()?.to_owned()))
}

pub fn apply(url: &str) -> Res<()> {
    let tmp = std::env::temp_dir().join("brume-new.exe");
    let mut body = get(url)?.into_body();
    std::io::copy(&mut body.as_reader(), &mut std::fs::File::create(&tmp)?)?;
    self_replace::self_replace(&tmp)?;
    let _ = std::fs::remove_file(tmp);
    Ok(())
}
