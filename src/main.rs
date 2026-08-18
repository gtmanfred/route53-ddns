use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;

use anyhow::{anyhow, Context, Result};
use aws_sdk_route53::types::{
    Change, ChangeAction, ChangeBatch, RrType, ResourceRecord, ResourceRecordSet,
};
use aws_sdk_route53::Client as Route53Client;
use clap::Parser;
use serde::{Deserialize, Serialize};

#[derive(Parser, Debug)]
#[command(about = "Update Route53 A/AAAA records for a dynamic-IP host")]
struct Args {
    /// Route53 hosted zone ID. Looked up by domain if omitted.
    #[arg(long)]
    zone_id: Option<String>,

    /// Record name to update.
    #[arg(long)]
    record: String,

    /// TTL to set on upsert.
    #[arg(long, default_value_t = 300)]
    ttl: i64,

    /// Print planned changes without calling AWS.
    #[arg(long, default_value_t = false)]
    dry_run: bool,

    /// Path to the local IP cache file.
    #[arg(long)]
    cache_file: Option<PathBuf>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Cache {
    v4: Option<String>,
    v6: Option<String>,
}

fn default_cache_path() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(|| PathBuf::from(".cache"));
    base.join("route53-ddns").join("cache.json")
}

fn load_cache(path: &PathBuf) -> Cache {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_cache(path: &PathBuf, cache: &Cache) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating cache dir {}", parent.display()))?;
    }
    let contents = serde_json::to_string_pretty(cache)?;
    std::fs::write(path, contents).with_context(|| format!("writing cache {}", path.display()))
}

async fn fetch_public_ip(family: IpAddr) -> Result<IpAddr> {
    let client = reqwest::Client::builder()
        .local_address(Some(family))
        .build()?;
    let text = client
        .get("http://icanhazip.com")
        .send()
        .await
        .with_context(|| format!("fetching public IP over {family:?} route"))?
        .text()
        .await?;
    text.trim()
        .parse::<IpAddr>()
        .with_context(|| format!("parsing icanhazip.com response: {text:?}"))
}

async fn find_zone_id(client: &Route53Client, domain: &str) -> Result<String> {
    let dns_name = format!("{}.", domain.trim_end_matches('.'));
    let resp = client
        .list_hosted_zones_by_name()
        .dns_name(&dns_name)
        .send()
        .await
        .context("listing hosted zones")?;
    let zone = resp
        .hosted_zones()
        .iter()
        .find(|z| z.name() == dns_name)
        .ok_or_else(|| anyhow!("no hosted zone found for {dns_name}"))?;
    Ok(zone.id().trim_start_matches("/hostedzone/").to_string())
}

async fn current_record_value(
    client: &Route53Client,
    zone_id: &str,
    record: &str,
    rr_type: RrType,
) -> Result<Option<String>> {
    let fqdn = format!("{}.", record.trim_end_matches('.'));
    let resp = client
        .list_resource_record_sets()
        .hosted_zone_id(zone_id)
        .start_record_name(&fqdn)
        .start_record_type(rr_type.clone())
        .max_items(1)
        .send()
        .await
        .context("reading current record set")?;
    Ok(resp
        .resource_record_sets()
        .iter()
        .find(|rrset| rrset.name() == fqdn && rrset.r#type() == &rr_type)
        .and_then(|rrset| rrset.resource_records().first())
        .map(|rr| rr.value().to_string()))
}

fn build_change(record: &str, rr_type: RrType, value: &str, ttl: i64) -> Result<Change> {
    let fqdn = record.trim_end_matches('.').to_string();
    let rrset = ResourceRecordSet::builder()
        .name(fqdn)
        .r#type(rr_type)
        .ttl(ttl)
        .resource_records(ResourceRecord::builder().value(value).build()?)
        .build()?;
    Ok(Change::builder()
        .action(ChangeAction::Upsert)
        .resource_record_set(rrset)
        .build()?)
}

/// Resolves one record type's desired state, consulting cache before a live
/// Route53 read, and returns a Change to apply only if an update is needed.
async fn resolve_record(
    client: &Route53Client,
    args: &Args,
    zone_id: &str,
    rr_type: RrType,
    family: IpAddr,
    cached: &mut Option<String>,
) -> Option<Change> {
    let label = match rr_type {
        RrType::A => "A",
        RrType::Aaaa => "AAAA",
        _ => "?",
    };

    let public_ip = match fetch_public_ip(family).await {
        Ok(ip) => ip.to_string(),
        Err(e) => {
            eprintln!("skipping {label}: failed to fetch public IP: {e:#}");
            return None;
        }
    };

    if cached.as_deref() == Some(public_ip.as_str()) {
        println!("{label}: unchanged ({public_ip}), cache hit, no API call");
        return None;
    }

    let live = match current_record_value(client, zone_id, &args.record, rr_type.clone()).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("skipping {label}: failed to read current record: {e:#}");
            return None;
        }
    };

    if live.as_deref() == Some(public_ip.as_str()) {
        println!("{label}: unchanged ({public_ip}), confirmed live, syncing cache");
        *cached = Some(public_ip);
        return None;
    }

    println!(
        "{label}: updating {:?} -> {public_ip}",
        live.unwrap_or_else(|| "<none>".to_string())
    );
    *cached = Some(public_ip.clone());
    match build_change(&args.record, rr_type, &public_ip, args.ttl) {
        Ok(change) => Some(change),
        Err(e) => {
            eprintln!("skipping {label}: failed to build change: {e:#}");
            None
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let cache_path = args.cache_file.clone().unwrap_or_else(default_cache_path);
    let mut cache = load_cache(&cache_path);

    let sdk_config = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
    let route53 = Route53Client::new(&sdk_config);

    let zone_id = match &args.zone_id {
        Some(z) => z.clone(),
        None => {
            let domain = args
                .record
                .splitn(2, '.')
                .nth(1)
                .ok_or_else(|| anyhow!("cannot derive parent domain from record {}", args.record))?
                .to_string();
            find_zone_id(&route53, &domain).await?
        }
    };

    let v4_change = resolve_record(
        &route53,
        &args,
        &zone_id,
        RrType::A,
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        &mut cache.v4,
    )
    .await;
    let v6_change = resolve_record(
        &route53,
        &args,
        &zone_id,
        RrType::Aaaa,
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        &mut cache.v6,
    )
    .await;

    let changes: Vec<Change> = [v4_change, v6_change].into_iter().flatten().collect();

    if changes.is_empty() {
        println!("no changes needed");
        save_cache(&cache_path, &cache)?;
        return Ok(());
    }

    let batch = ChangeBatch::builder()
        .set_changes(Some(changes))
        .build()
        .context("building change batch")?;

    if args.dry_run {
        println!(
            "dry-run, would submit change batch:\n{}",
            serde_json::to_string_pretty(&format!("{batch:?}"))?
        );
        return Ok(());
    }

    route53
        .change_resource_record_sets()
        .hosted_zone_id(&zone_id)
        .change_batch(batch)
        .send()
        .await
        .context("submitting Route53 change batch")?;

    save_cache(&cache_path, &cache)?;
    println!("done");
    Ok(())
}
