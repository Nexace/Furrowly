use anyhow::{Result, bail};
use clap::Subcommand;
use furrowly_core::engine::Engine;

#[derive(Subcommand)]
pub enum ExcludeAction {
    /// Exclude a domain and its subdomains.
    Add { domain: String },
    /// Remove an exclusion.
    Remove { domain: String },
    /// List exclusions.
    List {
        #[arg(long)]
        json: bool,
    },
}

pub async fn run(engine: &Engine, action: ExcludeAction) -> Result<()> {
    match action {
        ExcludeAction::Add { domain } => {
            println!("Excluded {}", engine.add_excluded_domain(&domain).await?);
        }
        ExcludeAction::Remove { domain } => {
            if !engine.remove_excluded_domain(&domain).await? {
                bail!("domain not excluded");
            }
            println!("Removed {}", crate::manage::clean(&domain));
        }
        ExcludeAction::List { json } => {
            let domains = engine.excluded_domains().await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&domains)?);
            } else {
                for domain in domains {
                    println!("{domain}");
                }
            }
        }
    }
    Ok(())
}
