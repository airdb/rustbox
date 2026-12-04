//! Adapter layer integrating `uutils/coreutils` (`uu_*` v0.13.0) applets into RustBox.

use std::ffi::OsString;
use std::io::Write;

use crate::applets::{Applet, AppletCategory, AppletKind, InstallDir};

pub(crate) fn prepare_uutil(crate_name: &str) {
    uucore::panic::preserve_inherited_sigpipe();
    uucore::panic::mute_sigpipe_panic();
    let canonical = uucore::get_canonical_util_name(crate_name);
    if let Err(err) = uucore::locale::setup_localization(canonical) {
        eprintln!("rustbox: could not initialize localization for '{canonical}': {err}");
        std::process::exit(99);
    }
}

pub(crate) fn finalize_uutil() {
    let _ = std::io::stdout().flush();
}

macro_rules! register_uu {
    ($list:expr, $feature:literal, $name:literal, $dir:expr, $util_crate:ident) => {
        #[cfg(feature = $feature)]
        {
            fn adapter(args: Vec<OsString>) -> i32 {
                $crate::coreutils::prepare_uutil(stringify!($util_crate));
                let code = $util_crate::uumain(args.into_iter());
                $crate::coreutils::finalize_uutil();
                code
            }
            $list.push(Applet {
                name: $name,
                install_dir: $dir,
                category: AppletCategory::Coreutils,
                kind: AppletKind::Direct(adapter),
            });
        }
    };
}

/// Populate `applets` with every enabled `uutils/coreutils` utility.
#[allow(clippy::too_many_lines)]
pub fn register_coreutils(applets: &mut Vec<Applet>) {
    use InstallDir::{Bin, UsrBin, UsrSbin};

    // Common coreutils
    register_uu!(applets, "coreutils-common", "[", UsrBin, uu_test);
    register_uu!(applets, "coreutils-common", "arch", Bin, uu_arch);
    register_uu!(applets, "coreutils-common", "b2sum", UsrBin, uu_b2sum);
    register_uu!(applets, "coreutils-common", "base32", Bin, uu_base32);
    register_uu!(applets, "coreutils-common", "base64", Bin, uu_base64);
    register_uu!(applets, "coreutils-common", "basename", UsrBin, uu_basename);
    register_uu!(applets, "coreutils-common", "basenc", UsrBin, uu_basenc);
    register_uu!(applets, "coreutils-common", "cat", Bin, uu_cat);
    register_uu!(applets, "coreutils-common", "cksum", UsrBin, uu_cksum);
    register_uu!(applets, "coreutils-common", "comm", UsrBin, uu_comm);
    register_uu!(applets, "coreutils-common", "cp", Bin, uu_cp);
    register_uu!(applets, "coreutils-common", "csplit", UsrBin, uu_csplit);
    register_uu!(applets, "coreutils-common", "cut", UsrBin, uu_cut);
    register_uu!(applets, "coreutils-common", "date", Bin, uu_date);
    register_uu!(applets, "coreutils-common", "dd", Bin, uu_dd);
    register_uu!(applets, "coreutils-common", "dir", UsrBin, uu_dir);
    register_uu!(applets, "coreutils-common", "dircolors", UsrBin, uu_dircolors);
    register_uu!(applets, "coreutils-common", "dirname", UsrBin, uu_dirname);
    register_uu!(applets, "coreutils-common", "echo", Bin, uu_echo);
    register_uu!(applets, "coreutils-common", "expand", UsrBin, uu_expand);
    register_uu!(applets, "coreutils-common", "expr", UsrBin, uu_expr);
    register_uu!(applets, "coreutils-common", "factor", UsrBin, uu_factor);
    register_uu!(applets, "coreutils-common", "false", Bin, uu_false);
    register_uu!(applets, "coreutils-common", "fmt", UsrBin, uu_fmt);
    register_uu!(applets, "coreutils-common", "fold", UsrBin, uu_fold);
    register_uu!(applets, "coreutils-common", "head", UsrBin, uu_head);
    register_uu!(applets, "coreutils-common", "hostid", UsrBin, uu_hostid);
    register_uu!(applets, "coreutils-common", "join", UsrBin, uu_join);
    register_uu!(applets, "coreutils-common", "link", Bin, uu_link);
    register_uu!(applets, "coreutils-common", "ln", Bin, uu_ln);
    register_uu!(applets, "coreutils-common", "ls", Bin, uu_ls);
    register_uu!(applets, "coreutils-common", "md5sum", UsrBin, uu_md5sum);
    register_uu!(applets, "coreutils-common", "mkdir", Bin, uu_mkdir);
    register_uu!(applets, "coreutils-common", "mktemp", Bin, uu_mktemp);
    register_uu!(applets, "coreutils-common", "mv", Bin, uu_mv);
    register_uu!(applets, "coreutils-common", "nl", UsrBin, uu_nl);
    register_uu!(applets, "coreutils-common", "numfmt", UsrBin, uu_numfmt);
    register_uu!(applets, "coreutils-common", "od", UsrBin, uu_od);
    register_uu!(applets, "coreutils-common", "paste", UsrBin, uu_paste);
    register_uu!(applets, "coreutils-common", "pathchk", UsrBin, uu_pathchk);
    register_uu!(applets, "coreutils-common", "pr", UsrBin, uu_pr);
    register_uu!(applets, "coreutils-common", "printenv", Bin, uu_printenv);
    register_uu!(applets, "coreutils-common", "printf", UsrBin, uu_printf);
    register_uu!(applets, "coreutils-common", "ptx", UsrBin, uu_ptx);
    register_uu!(applets, "coreutils-common", "pwd", Bin, uu_pwd);
    register_uu!(applets, "coreutils-common", "readlink", UsrBin, uu_readlink);
    register_uu!(applets, "coreutils-common", "realpath", UsrBin, uu_realpath);
    register_uu!(applets, "coreutils-common", "rm", Bin, uu_rm);
    register_uu!(applets, "coreutils-common", "rmdir", Bin, uu_rmdir);
    register_uu!(applets, "coreutils-common", "seq", UsrBin, uu_seq);
    register_uu!(applets, "coreutils-common", "sha1sum", UsrBin, uu_sha1sum);
    register_uu!(applets, "coreutils-common", "sha224sum", UsrBin, uu_sha224sum);
    register_uu!(applets, "coreutils-common", "sha256sum", UsrBin, uu_sha256sum);
    register_uu!(applets, "coreutils-common", "sha384sum", UsrBin, uu_sha384sum);
    register_uu!(applets, "coreutils-common", "sha512sum", UsrBin, uu_sha512sum);
    register_uu!(applets, "coreutils-common", "shred", UsrBin, uu_shred);
    register_uu!(applets, "coreutils-common", "shuf", UsrBin, uu_shuf);
    register_uu!(applets, "coreutils-common", "sleep", Bin, uu_sleep);
    register_uu!(applets, "coreutils-common", "sort", UsrBin, uu_sort);
    register_uu!(applets, "coreutils-common", "split", UsrBin, uu_split);
    register_uu!(applets, "coreutils-common", "sum", UsrBin, uu_sum);
    register_uu!(applets, "coreutils-common", "tac", UsrBin, uu_tac);
    register_uu!(applets, "coreutils-common", "tail", UsrBin, uu_tail);
    register_uu!(applets, "coreutils-common", "tee", UsrBin, uu_tee);
    register_uu!(applets, "coreutils-common", "test", UsrBin, uu_test);
    register_uu!(applets, "coreutils-common", "touch", Bin, uu_touch);
    register_uu!(applets, "coreutils-common", "tr", UsrBin, uu_tr);
    register_uu!(applets, "coreutils-common", "true", Bin, uu_true);
    register_uu!(applets, "coreutils-common", "truncate", UsrBin, uu_truncate);
    register_uu!(applets, "coreutils-common", "tsort", UsrBin, uu_tsort);
    register_uu!(applets, "coreutils-common", "tty", UsrBin, uu_tty);
    register_uu!(applets, "coreutils-common", "uname", Bin, uu_uname);
    register_uu!(applets, "coreutils-common", "unexpand", UsrBin, uu_unexpand);
    register_uu!(applets, "coreutils-common", "uniq", UsrBin, uu_uniq);
    register_uu!(applets, "coreutils-common", "unlink", UsrBin, uu_unlink);
    register_uu!(applets, "coreutils-common", "vdir", UsrBin, uu_vdir);
    register_uu!(applets, "coreutils-common", "wc", UsrBin, uu_wc);
    register_uu!(applets, "coreutils-common", "yes", UsrBin, uu_yes);

    // Tier 1 utilities
    register_uu!(applets, "coreutils-tier1", "df", Bin, uu_df);
    register_uu!(applets, "coreutils-tier1", "du", UsrBin, uu_du);
    register_uu!(applets, "coreutils-tier1", "env", UsrBin, uu_env);
    register_uu!(applets, "coreutils-tier1", "hostname", Bin, uu_hostname);
    register_uu!(applets, "coreutils-tier1", "kill", Bin, uu_kill);
    register_uu!(applets, "coreutils-tier1", "more", Bin, uu_more);
    register_uu!(applets, "coreutils-tier1", "nice", Bin, uu_nice);
    register_uu!(applets, "coreutils-tier1", "nohup", UsrBin, uu_nohup);
    register_uu!(applets, "coreutils-tier1", "nproc", UsrBin, uu_nproc);
    register_uu!(applets, "coreutils-tier1", "sync", Bin, uu_sync);
    register_uu!(applets, "coreutils-tier1", "timeout", UsrBin, uu_timeout);
    #[cfg(feature = "coreutils-tier1")]
    applets.push(Applet {
        name: "uptime",
        install_dir: UsrBin,
        category: AppletCategory::Coreutils,
        kind: AppletKind::Direct(crate::uptime::uptime_main),
    });
    register_uu!(applets, "coreutils-tier1", "whoami", UsrBin, uu_whoami);

    // Unix-specific coreutils
    register_uu!(applets, "coreutils-unix", "chgrp", Bin, uu_chgrp);
    register_uu!(applets, "coreutils-unix", "chmod", Bin, uu_chmod);
    register_uu!(applets, "coreutils-unix", "chown", Bin, uu_chown);
    register_uu!(applets, "coreutils-unix", "chroot", UsrSbin, uu_chroot);
    register_uu!(applets, "coreutils-unix", "groups", UsrBin, uu_groups);
    register_uu!(applets, "coreutils-unix", "id", UsrBin, uu_id);
    register_uu!(applets, "coreutils-unix", "install", UsrBin, uu_install);
    register_uu!(applets, "coreutils-unix", "logname", UsrBin, uu_logname);
    register_uu!(applets, "coreutils-unix", "mkfifo", UsrBin, uu_mkfifo);
    register_uu!(applets, "coreutils-unix", "mknod", Bin, uu_mknod);
    register_uu!(applets, "coreutils-unix", "stat", Bin, uu_stat);
    register_uu!(applets, "coreutils-unix", "stty", Bin, uu_stty);
}
