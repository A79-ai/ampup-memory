//! `connect --app <name>`: how each cloud chat app adds the memory as a remote MCP connector, on the web and on the
//! phone, and the instructions to paste into it so it runs sessions, recalls and remembers (cloud apps run no hooks).
//!
//! The steps below are each vendor's own help pages as of [`CHECKED`]. The instructions (and claude.ai's skill) are
//! not written here: they are rendered from the same template as the AmpUp Memory skills, as `ampup-memory skills
//! export --app <target>` writes them, so the two never drift.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use memstore_client::hook_install::skills;

use crate::files;

/// When the steps below were checked against each vendor's help pages.
pub const CHECKED: &str = "2026-11-30";

/// One app's way in.
pub struct App {
    /// Its `--app` name.
    pub name: &'static str,
    pub label: &'static str,
    /// The `skills export --app` target for it.
    export: &'static str,
    /// Whether it can add a remote MCP server by its URL at all (as documented).
    remote_mcp: bool,
    /// Who can add one (plans, admins, region).
    who: &'static str,
    /// Adding it on the web or desktop; `{url}` is the server's /mcp URL.
    web: &'static [&'static str],
    /// On the phone.
    phone: &'static str,
    /// What the app shows at the sign-in step.
    sign_in: &'static str,
    /// Turning it on in a chat.
    in_chat: &'static str,
    /// Where the instructions go.
    paste: &'static [&'static str],
    /// The source pages.
    sources: &'static [&'static str],
}

pub const APPS: &[App] = &[
    App {
        name: "claude",
        label: "Claude (claude.ai, Claude Desktop, the Claude phone apps)",
        export: "claude-ai",
        remote_mcp: true,
        who: "Every plan (Free allows one custom connector). On Team and Enterprise an Owner adds it for the \
              organization. Claude reaches the server from Anthropic's cloud: it must be reachable from the \
              internet on port 443 (`ampup-memory front --tailscale funnel` or `front --acme`).",
        web: &[
            "Customize > Connectors, then + Add > Add custom connector. (Team and Enterprise: an Owner goes to \
             Organization settings > Connectors > Add > Custom > Web; members then click Connect under \
             Customize > Connectors.)",
            "Name: AmpUp Memory. Remote MCP server URL: {url}",
            "Authentication: Sign in now. OAuth client: Use Claude's published identity (recommended) or Register \
             automatically; this server takes both. Leave Request headers empty. Click Add.",
        ],
        phone: "Add it on the web or in Claude Desktop; the iOS and Android apps then use it. Adding one on the \
                phone is not documented.",
        sign_in: "A browser page from this server, which returns to claude.ai.",
        in_chat: "+ > Connectors, and turn AmpUp Memory on.",
        paste: &[
            "Upload the skill: Customize > Skills, upload {zip} and turn it on (skills need code execution on).",
            "A skill loads only when Claude judges it relevant, so for every chat also paste the instructions into \
             your personal preferences (Settings, your instructions for Claude) or a project's instructions.",
        ],
        sources: &[
            "https://support.claude.com/en/articles/11175166",
            "https://support.claude.com/en/articles/12512198",
        ],
    },
    App {
        name: "chatgpt",
        label: "ChatGPT",
        export: "chatgpt",
        remote_mcp: true,
        who: "Business and Enterprise/Edu (on Business, only admins and owners create it); Pro can connect custom \
              MCP servers with read/fetch permissions only, so it searches but may not remember. Plus and Free aren't \
              listed. Developer mode isn't needed.",
        web: &[
            "On chatgpt.com: Plugins, then the + button > Add custom MCP server.",
            "Name: AmpUp Memory. Under Connection, the URL: {url}. Authentication: OAuth.",
            "Tick \"I understand and want to continue\", then Create as a plugin.",
        ],
        phone: "Web only: OpenAI says custom MCP servers can't be connected on mobile.",
        sign_in: "A browser page from this server, which returns to chatgpt.com.",
        in_chat: "Type @ and pick AmpUp Memory: the choice applies to that message.",
        paste: &[
            "Settings > Personalization (Enable customization on) > Custom instructions; on the phone, Settings > \
             Customize ChatGPT. Free and Go take 1,500 characters, paid plans 5,000: the text fits both. In a \
             project, its instructions take precedence.",
        ],
        sources: &[
            "https://help.openai.com/en/articles/12584461",
            "https://help.openai.com/en/articles/8096356",
        ],
    },
    App {
        name: "gemini",
        label: "The Gemini app (gemini.google.com, the Gemini phone app)",
        export: "gemini-app",
        remote_mcp: true,
        who: "18 or over and in the US, a personal Google Account (not a work or school one), with Gemini Apps \
              activity (History) on.",
        web: &[
            "On gemini.google.com: Settings > Connected Apps (if it isn't there: Personal Intelligence > Connected \
             Apps).",
            "Under Custom apps, Add a custom app, and enter {url}. Click Next and follow the steps. No credentials \
             are needed: this server lets apps register themselves.",
        ],
        phone: "Only in the web app: on a phone, open gemini.google.com in the browser to add it. The Gemini app then \
                uses it.",
        sign_in: "Gemini registers itself (this server supports Dynamic Client Registration, so it needs no \
                  credentials) and opens a browser page from this server.",
        in_chat: "Type @ and pick it, so Gemini uses it for that prompt. Gemini asks you to confirm any write.",
        paste: &[
            "Personal Intelligence > Instructions for Gemini > Add + (in the phone app: Menu > your profile picture > \
             Personal Intelligence > Instructions for Gemini). Google lists a Google AI plan and Memory on among its \
             requirements.",
            "Or a skill: on gemini.google.com, Customize > Skills > Create > Create manually, named ampup-memory, \
             with the text as its instructions. (Gems, which skills replace, are read-only since 2026-11-17 and are \
             removed on 2026-12-17.)",
        ],
        sources: &[
            "https://support.google.com/gemini/answer/17209137",
            "https://support.google.com/gemini/answer/16598625",
            "https://support.google.com/gemini/answer/17094296",
            "https://support.google.com/gemini/answer/18560919",
        ],
    },
    App {
        name: "muse",
        label: "Muse (Meta's personal AI agent: iOS, Android, muse.ai)",
        export: "muse",
        remote_mcp: false,
        who: "Meta documents no way to add a remote MCP server by its URL. Settings > Connectors lists connectors \
              Meta has reviewed; for other services, Muse builds a Custom Connector in chat from an API's details, \
              or a developer submits one at platform.muse.ai for Meta's review. Whether either can use this \
              server's sign-in is not documented, and untested.",
        web: &[
            "Fallback: connect Claude, ChatGPT, the Gemini app or Perplexity instead.",
            "If your Muse does offer a field for an MCP server URL, enter {url} with OAuth sign-in, as for any other \
             app (`--app other`).",
        ],
        phone: "No documented way either.",
        sign_in: "Not documented.",
        in_chat: "Not documented.",
        paste: &[
            "Where Muse takes standing instructions about you (its personality and memories settings), if it gets \
             the connector.",
        ],
        sources: &[
            "https://about.fb.com/news/2026/09/introducing-muse-personal-ai-agent/",
            "https://platform.muse.ai/docs",
        ],
    },
    App {
        name: "perplexity",
        label: "Perplexity",
        export: "perplexity",
        remote_mcp: true,
        who: "Pro, Max and Enterprise. In an organization, an admin must turn on \"Allow members to add custom \
              connectors\".",
        web: &[
            "Plugins > Add custom > Add MCP connector > Remote (the Mac app: Plugins > Add custom > Connector > Add \
             MCP connector).",
            "Name: AmpUp Memory. MCP server URL: {url}. Advanced: Authentication OAuth, Transport Streamable HTTP, \
             Network access Public. No client ID is needed (this server lets apps register themselves).",
            "Tick the risk box, click Add, then click the connector's card to sign in and turn it on.",
        ],
        phone: "Not documented.",
        sign_in: "Perplexity registers itself (Dynamic Client Registration; no client ID needed) and opens a browser \
                  page from this server, which returns to perplexity.ai/rest/connections/oauth_callback.",
        in_chat: "Pick it in the thread's connector picker or @mention it; in a project, choose it under the \
                  project's Plugins.",
        paste: &[
            "Your avatar > All Settings > Personalization > Custom instructions; or in a project, See all settings \
             > General > Instructions (up to 8,000 characters).",
        ],
        sources: &[
            "https://www.perplexity.ai/help-center/en/articles/13915507-adding-custom-remote-connectors",
            "https://www.perplexity.ai/changelog/what-we-shipped---march-13-2026",
            "https://www.perplexity.ai/help-center/en/articles/10352993-account-settings",
            "https://www.perplexity.ai/help-center/en/articles/10352961-what-are-spaces",
        ],
    },
    App {
        name: "other",
        label: "Any other app that adds a remote MCP server",
        export: "chat",
        remote_mcp: true,
        who: "Any app or agent that can add a remote MCP server (custom connector) with OAuth sign-in.",
        web: &[
            "Add a remote MCP server with the URL {url}, transport Streamable HTTP, authentication OAuth.",
            "Let the app register itself (Dynamic Client Registration at /register) or identify itself by a Client \
             ID Metadata Document: no client ID or secret is needed.",
        ],
        phone: "As the app allows.",
        sign_in: "A browser page from this server.",
        in_chat: "As the app allows.",
        paste: &["Wherever the app takes standing or system instructions."],
        sources: &[],
    },
];

/// The app `name` names, where it is one of [`APPS`].
pub fn find(name: &str) -> Option<&'static App> {
    let n = name.to_ascii_lowercase();
    APPS.iter().find(|a| a.name == n)
}

/// Prints `app`'s steps for the server at `url`, and writes (and prints) its instructions, under `<dir>/apps/`.
pub fn guide(app: &App, url: &str, dir: &Path) -> Result<()> {
    let out = dir.join("apps");
    let made = export(app, &out);
    let zip = match &made {
        Ok(m) => m.zip.as_ref().map(|z| z.display().to_string()),
        Err(_) => None,
    }
    .unwrap_or_else(|| "the skill zip".into());
    let fill = |s: &str| s.replace("{url}", url).replace("{zip}", &zip);

    println!("  {} (steps as of {CHECKED}):", app.label);
    println!();
    if !app.remote_mcp {
        println!(
            "    Its vendor documents no way to add a remote MCP server by its URL (and it is untested here): see \
             the fallback below."
        );
    }
    println!("    Who: {}", fill(app.who));
    for (i, s) in app.web.iter().enumerate() {
        println!("    {}. {}", i + 1, fill(s));
    }
    println!("    On the phone: {}", fill(app.phone));
    if app.remote_mcp {
        println!(
            "    Sign-in: {} It shows a 6-digit code: type it here.",
            fill(app.sign_in)
        );
        println!("    In a chat: {}", fill(app.in_chat));
    }
    println!();
    match &made {
        Ok(m) => {
            println!(
                "  Then give it the instructions, so it opens a session, searches your memory before guessing, \
                 asks for advice, remembers what you settle and ends the session:"
            );
            for s in app.paste {
                println!("    - {}", fill(s));
            }
            println!("  The instructions (also in {}):", m.instructions.display());
            println!();
            println!("-----8<-----");
            println!("{}", m.text.trim_end());
            println!("-----8<-----");
        }
        Err(e) => println!("  The instructions to paste couldn't be made: {e:#}"),
    }
    println!();
    println!(
        "  The app searches your memory and gets advice at once. What it remembers, and its conversations, wait \
         for your approval: `ampup-memory held list`, then `held approve ID` or `held reject ID`."
    );
    if !app.sources.is_empty() {
        println!("  Sources: {}", app.sources.join(" "));
    }
    println!();
    Ok(())
}

/// What [`export`] wrote.
pub struct Made {
    pub instructions: PathBuf,
    pub text: String,
    pub zip: Option<PathBuf>,
}

/// `app`'s instructions (and, for claude.ai, its skill as an uploadable zip), written under `out`: the same text
/// `ampup-memory skills export --app <target>` writes, rendered here from the skills' template.
pub fn export(app: &App, out: &Path) -> Result<Made> {
    let chat = skills::chat_export(app.export)?
        .with_context(|| format!("{} isn't a chat app `skills export` knows", app.export))?;
    files::create_private_dir(out)?;
    let instructions = out.join(format!("{}-instructions.md", app.name));
    std::fs::write(&instructions, &chat.instructions)
        .with_context(|| format!("write {}", instructions.display()))?;
    let zip = match &chat.skill {
        Some(skill_md) => {
            let z = out.join(format!("{}-skill.zip", skills::CHAT_SKILL));
            write_skill_zip(&z, skill_md.as_bytes())?;
            Some(z)
        }
        None => None,
    };
    Ok(Made {
        instructions,
        text: chat.instructions,
        zip,
    })
}

/// An Agent Skill as claude.ai uploads it: a zip whose top level is the skill's folder, named as the skill.
fn write_skill_zip(path: &Path, skill_md: &[u8]) -> Result<()> {
    use zip::write::SimpleFileOptions;
    let skill = skills::CHAT_SKILL;
    let f = std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?;
    let mut z = zip::ZipWriter::new(f);
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    z.add_directory(format!("{skill}/"), opts.unix_permissions(0o755))?;
    z.start_file(format!("{skill}/SKILL.md"), opts.unix_permissions(0o644))?;
    z.write_all(skill_md)?;
    z.finish()?;
    Ok(())
}
