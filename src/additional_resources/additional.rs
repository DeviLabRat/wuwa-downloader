use std::path::Path;

use colored::Colorize;
use reqwest::Client;

use super::{
    AdditionalResourcesSettings, choose_resources, discover_videos, hotfix, resource_context,
};
use crate::config::{
    cfg::{Config, ResourceItem},
    status::Status,
};
use crate::io::util::ask_choice;

struct Content {
    videos: bool,
    core: bool,
}

fn choose_content() -> Result<Option<Content>, String> {
    println!("\n{} Additional Resource Selection", Status::info());
    let options = ["Videos", "Core hotfixes", "Both", "Cancel"];
    for (i, label) in options.iter().enumerate() {
        println!("{} {}. {label}", Status::question(), i + 1);
    }
    println!();

    let selected = ask_choice("Choose resources to download", options.len())?;
    let content = match options[selected] {
        "Videos" => Content {
            videos: true,
            core: false,
        },
        "Core hotfixes" => Content {
            videos: false,
            core: true,
        },
        "Both" => Content {
            videos: true,
            core: true,
        },
        _ => return Ok(None),
    };
    Ok(Some(content))
}

pub async fn discover_resources(
    client: &Client,
    folder: &Path,
    settings: &AdditionalResourcesSettings,
) -> Result<Option<(Config, Vec<ResourceItem>)>, String> {
    let context = resource_context(client, folder, settings).await?;
    let content = if super::manifest::supports_videos(&context.package_version)? {
        let Some(content) = choose_content()? else {
            return Ok(None);
        };
        content
    } else {
        Content {
            videos: false,
            core: true,
        }
    };
    let mut resources = Vec::new();
    let mut quality = None;
    if content.core {
        let plan = hotfix::discover_core(client, &mut quality, settings, &context).await?;
        for (group, version) in &plan.versions {
            println!("{} {group}: {}", Status::info(), version.cyan());
        }
        resources.extend(plan.resources);
    }
    let core_files = resources.len();
    if content.videos {
        let plan = discover_videos(client, &mut quality, settings, &context).await?;
        let Some(videos) = choose_resources(&plan)? else {
            return Ok(None);
        };
        resources.extend(videos);
    }
    println!("\n{} Summary", Status::info());
    for (label, selected, items) in [
        ("Core hotfixes", content.core, &resources[..core_files]),
        ("Videos", content.videos, &resources[core_files..]),
    ] {
        if selected {
            let bytes: u64 = items.iter().filter_map(|item| item.size).sum();
            println!(
                "{} {label}: {} files ({:.2} GiB)",
                Status::info(),
                items.len().to_string().cyan(),
                bytes as f64 / 1024_f64.powi(3)
            );
        }
    }
    Ok(Some((context.config(), resources)))
}
