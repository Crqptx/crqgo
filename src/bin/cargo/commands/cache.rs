use std::time::Duration;

use cargo::ops::{self, CleanContext};
use cargo::util::HumanBytes;
use cargo::workspace::gc::{Gc, GcOpts};
use cargo::workspace::global_cache_tracker::GlobalCacheTracker;

use crate::command_prelude::*;
use crate::util::cache_lock::CacheLockMode;
use crate::util::time_span::parse_time_span;

pub fn cli() -> Command {
    subcommand("cache")
        .about("Inspect and garbage-collect the shared CAS cache")
        .arg_silent_suggestion()
        .subcommand(
            subcommand("gc")
                .about("Garbage-collect shared storage and stale build directories")
                .arg_dry_run("Display what would be deleted without deleting anything")
                .arg(
                    opt(
                        "max-shared-storage-age",
                        "Deletes shared object data not used since the given age",
                    )
                    .value_name("DURATION")
                    .value_parser(parse_time_span),
                )
                .arg(
                    opt(
                        "max-build-dir-age",
                        "Deletes orphaned build directories not used since the given age",
                    )
                    .value_name("DURATION")
                    .value_parser(parse_time_span),
                ),
        )
}

pub fn exec(gctx: &mut GlobalContext, args: &ArgMatches) -> CliResult {
    match args.subcommand() {
        Some(("gc", args)) => gc(gctx, args),
        Some((cmd, _)) => unreachable!("unexpected command {}", cmd),
        None => status(gctx, args),
    }
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

fn hb(bytes: u64) -> String {
    format!("{:.1}", HumanBytes(bytes))
}

fn status(gctx: &mut GlobalContext, args: &ArgMatches) -> CliResult {
    let ws = args.workspace(gctx).ok();
    let status = ops::cache_status(gctx, ws.as_ref())?;

    let mut out = String::new();
    out.push_str(&format!(
        "Shared object storage ({})\n",
        status.storage_root.display()
    ));
    if !status.storage_enabled {
        out.push_str("  (disabled by configuration)\n");
    }
    out.push_str(&format!(
        "  Objects:          {} files ({} on disk, {} referenced by live builds)\n",
        status.objects_count,
        hb(status.objects_bytes),
        hb(status.live_bytes)
    ));
    out.push_str(&format!(
        "  Index entries:    {} keys\n",
        status.index_count
    ));
    out.push_str(&format!("  Build manifests:  {}\n", status.manifests_count));

    match &status.target_dir {
        Some(target_dir) => {
            let artifacts = status
                .target_bytes
                .saturating_sub(status.build_bytes + status.incremental_bytes);
            out.push_str(&format!("Workspace target/ ({})\n", target_dir.display()));
            out.push_str(&format!(
                "  Size:             {} (build/ {}, incremental/ {}, artifacts {})\n",
                hb(status.target_bytes),
                hb(status.build_bytes),
                hb(status.incremental_bytes),
                hb(artifacts)
            ));
            out.push_str(&format!(
                "  Stale units:      {} unit dirs older than 14 days ({} reclaimable)\n",
                status.stale_unit_count,
                hb(status.stale_bytes)
            ));
        }
        None => {
            out.push_str("Workspace target/:   (no workspace found from the current directory)\n");
        }
    }

    out.push_str("Engine (crqgo defaults)\n");
    out.push_str(&format!(
        "  CAS restore:      {}     Ephemeral: {}     Thin pruning: {}\n",
        on_off(status.storage_enabled),
        on_off(status.ephemeral),
        on_off(status.thin)
    ));
    out.push_str(&format!(
        "  Fine-grain locks: {}     Checksum freshness: {}\n",
        on_off(status.fine_grain_locking),
        on_off(status.checksum_freshness)
    ));
    out.push_str(
        "\nRun `crqgo cache gc` to reclaim space (30d storage / 14d build-dir defaults).\n",
    );

    cargo::drop_print!(gctx, "{out}");
    Ok(())
}

fn gc(gctx: &mut GlobalContext, args: &ArgMatches) -> CliResult {
    let duration_opt = |opt: &str| -> Option<Duration> { args.get_one::<Duration>(opt).copied() };
    let mut gc_opts = GcOpts {
        max_shared_storage_age: duration_opt("max-shared-storage-age"),
        max_build_dir_age: duration_opt("max-build-dir-age"),
        ..Default::default()
    };
    if !gc_opts.is_shared_storage_opt_set() && !gc_opts.is_build_dir_opt_set() {
        gc_opts.update_for_auto_gc(gctx)?;
        // `crqgo cache gc` only manages shared storage and build dirs;
        // leave the download cache to `cargo clean gc`.
        gc_opts.max_src_age = None;
        gc_opts.max_crate_age = None;
        gc_opts.max_index_age = None;
        gc_opts.max_git_co_age = None;
        gc_opts.max_git_db_age = None;
        gc_opts.max_src_size = None;
        gc_opts.max_crate_size = None;
        gc_opts.max_git_size = None;
        gc_opts.max_download_size = None;
    }

    let ws = args.workspace(gctx).ok();
    let build_dir = ws.as_ref().map(|ws| ws.build_dir().into_path_unlocked());

    let _lock = gctx.acquire_package_cache_lock(CacheLockMode::MutateExclusive)?;
    let mut cache_track = GlobalCacheTracker::new(gctx)?;
    let mut gc = Gc::new(gctx, &mut cache_track, build_dir)?;
    let mut clean_ctx = CleanContext::new(gctx);
    clean_ctx.dry_run = args.dry_run();
    gc.gc(&mut clean_ctx, &gc_opts)?;
    clean_ctx.display_summary()?;
    Ok(())
}
