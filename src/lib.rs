#![allow(clippy::rc_buffer)]

mod branching;
mod build_manifest;
mod config;
mod curl_helper;
mod discourse;
mod fastly;
mod github;
mod recompress;
mod sign;
mod smoke_test;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;
use std::{collections::HashSet, env};

use crate::build_manifest::BuildManifest;
use crate::config::Channel;
use crate::sign::Signer;
use crate::smoke_test::SmokeTester;
use anyhow::Error;
use curl::easy::Easy;
use fs2::FileExt;
use github::{CreateTag, Github};
use serde::Deserialize;
use tempfile::NamedTempFile;

pub use crate::config::RustcConfig;

const TARGET: &str = env!("TARGET");

pub struct Context {
    work: PathBuf,
    handle: Easy,
    config: RustcConfig,
    date: String,
    current_version: Option<String>,
    current_cargo_version: Option<String>,
}

impl Context {
    pub fn new(work: PathBuf, config: RustcConfig) -> Result<Self, Error> {
        let date = jiff::Timestamp::now()
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .date()
            .to_string();

        // Configure the right amount of Rayon threads.
        rayon::ThreadPoolBuilder::new()
            .num_threads(config.num_threads)
            .build_global()?;

        Ok(Context {
            work,
            config,
            date,
            handle: Easy::new(),
            current_version: None,
            current_cargo_version: None,
        })
    }

    pub fn run(&mut self) -> Result<(), Error> {
        let _lock = self.lock()?;
        match self.config.action {
            config::Action::PromoteRelease => self.do_release()?,
            config::Action::PromoteBranches => self.do_branching()?,
        }
        Ok(())
    }

    /// Locks execution of concurrent invocations of this script in case one
    /// takes a long time to run. The call to `try_lock_exclusive` will fail if
    /// the lock is held already
    fn lock(&mut self) -> Result<File, Error> {
        fs::create_dir_all(&self.work)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(self.work.join(".lock"))?;
        file.try_lock_exclusive()?;
        Ok(file)
    }

    fn get_commit_sha(&self) -> Result<String, Error> {
        if let Some(commit) = self.config.override_commit.clone() {
            return Ok(commit);
        }

        // git2 requires a git repository to be able to connect to a remote and fetch metadata, so
        // this creates an empty repository in a temporary directory. It will be deleted once the
        // function returns.
        let temp = tempfile::tempdir()?;
        let repo = git2::Repository::init(temp.path())?;

        let mut remote = repo.remote("origin", &self.config.repository)?;
        remote.connect(git2::Direction::Fetch)?;

        let git_ref = match self.config.channel {
            Channel::Nightly => remote.default_branch()?.as_str().unwrap().to_string(),
            Channel::Beta => "refs/heads/beta".to_string(),
            Channel::Stable => "refs/heads/stable".to_string(),
        };

        for head in remote.list()? {
            if head.name() == git_ref {
                return Ok(hex::encode(head.oid().as_bytes()));
            }
        }
        anyhow::bail!("missing git ref in {}: {}", self.config.repository, git_ref);
    }

    fn do_release(&mut self) -> Result<(), Error> {
        let rev = self.get_commit_sha()?;
        println!("{} rev is {}", self.config.channel, rev);

        // Download the current live manifest for the channel we're releasing.
        // Through that we learn the current version of the release.
        let manifest = self.download_top_level_manifest()?;
        let previous_version = manifest["pkg"]["rust"]["version"]
            .as_str()
            .expect("rust version not a string");
        println!("previous version: {previous_version}");

        // If the previously released version is the same rev, then there's
        // nothing for us to do, nothing has changed.
        // For nightly, we want to release every night, even if it's the same as the previous one,
        // to make it easier for people and tools to use.
        if !self.config.bypass_startup_checks
            && self.config.channel != Channel::Nightly
            && previous_version.contains(&rev[..7])
        {
            println!("found rev in previous version, skipping");
            println!("set PROMOTE_RELEASE_BYPASS_STARTUP_CHECKS=1 to bypass the check");
            return Ok(());
        }

        // During normal operations we don't want multiple releases to happen on the same channel
        // in the same day. This check prevents that, and it can be skipped by setting an
        // environment variable if the person doing the release really wants that.
        if !self.config.bypass_startup_checks && self.dated_manifest_exists()? {
            println!(
                "another release on the {} channel was done today ({}), skipping",
                self.config.channel, self.date
            );
            println!("set PROMOTE_RELEASE_BYPASS_STARTUP_CHECKS=1 to bypass the check");
            return Ok(());
        }

        // We may still not do a release if the version number hasn't changed.
        // To learn about the current branch's version number we download
        // artifacts and look inside.
        //
        // If revisions of the current release and the current branch are
        // different and the versions are the same then there's nothing for us
        // to do. This represents a scenario where changes have been merged to
        // the stable/beta branch but the version bump hasn't happened yet.
        self.download_artifacts(&rev)?;
        // The bypass_startup_checks condition is after the function call since we need that
        // function to run even if we wan to discard its output (it fetches and stores the current
        // version we're about to release).
        if self.current_version_same(previous_version)? && !self.config.bypass_startup_checks {
            println!("version hasn't changed, skipping");
            println!("set PROMOTE_RELEASE_BYPASS_STARTUP_CHECKS=1 to bypass the check");
            return Ok(());
        }

        self.assert_all_components_present()?;

        // Ok we've now determined that a release needs to be done.

        let mut signer = Signer::new(&self.config)?;

        let build_manifest = BuildManifest::new(self)?;
        let smoke_test = SmokeTester::new(&[self.smoke_manifest_dir(), self.dl_dir()])?;

        // This step is just a discovery of unused files so we can prune them prior to
        // recompression...
        let execution = build_manifest.run(
            &format!("{}/{}", self.config.upload_addr, self.config.upload_dir),
            &self.real_manifest_dir(),
        )?;

        // Removes files that we are not shipping from the files we're about to upload.
        self.prune_unused_files(&execution.shipped_files)?;

        // Generate recompressed artifacts from the input set. This invalidates signatures etc
        // produced in the earlier step so we'll need to re-run the manifest building.
        self.recompress(&self.dl_dir())?;

        // Since we recompressed, need to clear out the checksum cache.
        build_manifest.clear_checksum_cache()?;

        // Now generate the real manifests, pointing to the public download endpoint. This will
        // also generate a cache of all the checksums generated by build-manifest.
        let execution = build_manifest.run(
            &format!("{}/{}", self.config.upload_addr, self.config.upload_dir),
            &self.real_manifest_dir(),
        )?;

        // Then another set of manifests is generated pointing to the smoke test server. These
        // manifests will be discarded later.
        build_manifest.run(
            &format!("http://{}/dist", smoke_test.server_addr()),
            &self.smoke_manifest_dir(),
        )?;

        // Sign both the downloaded artifacts and all the generated manifests. The signatures
        // of the downloaded files and the real manifests are permanent, while the signatures
        // for the smoke test manifests will be discarded later.
        signer.override_checksum_cache(execution.checksum_cache);
        signer.sign_directory(&self.dl_dir())?;
        signer.sign_directory(&self.real_manifest_dir())?;
        signer.sign_directory(&self.smoke_manifest_dir())?;

        // Ensure the release is downloadable from rustup and can execute a basic binary.
        smoke_test.test(&self.config.channel)?;

        // Merge the generated manifests with the downloaded artifacts.
        for entry in std::fs::read_dir(self.real_manifest_dir())? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                std::fs::rename(entry.path(), self.dl_dir().join(entry.file_name()))?;
            }
        }

        self.publish_archive()?;
        self.publish_docs()?;
        self.publish_release()?;

        self.invalidate_releases()?;
        self.update_manifests_txt()?;
        self.invalidate_manifests_txt()?;

        // Clean up after ourselves to avoid leaving gigabytes of artifacts
        // around.
        let _ = fs::remove_dir_all(self.dl_dir());

        // This takes care of announcing stable releases (whether dev-static or not) on the blog
        // and internals.
        self.blog_and_discourse()?;

        // We do this last, since it triggers triagebot posting the GitHub
        // release announcement (and since this is not actually really
        // important).
        self.tag_release(&rev, &mut signer)?;

        // Redeploy the website to reload the new stable version
        if let Some(mut github) = self.config.github() {
            github
                .token("rust-lang/www.rust-lang.org")?
                .workflow_dispatch("main.yml", "main")?;
        }

        Ok(())
    }

    fn load_version(&mut self, mut filter: impl FnMut(&str) -> bool) -> Result<String, Error> {
        let mut current = None;
        for e in self.dl_dir().read_dir()? {
            let e = e?;
            let filename = e.file_name().into_string().unwrap();
            if !(filter(&filename) && filename.ends_with(".tar.xz")) {
                continue;
            }
            println!("looking inside {filename} for a version");

            let file = File::open(e.path())?;
            let reader = xz2::read::XzDecoder::new(file);
            let mut archive = tar::Archive::new(reader);

            let mut version_file = None;
            for entry in archive.entries()? {
                let entry = entry?;
                let path = entry.path()?;
                if let Some(path) = path.iter().nth(1)
                    && path == Path::new("version")
                {
                    version_file = Some(entry);
                    break;
                }
            }
            if let Some(mut entry) = version_file {
                let mut contents = String::new();
                entry.read_to_string(&mut contents)?;
                current = Some(contents);

                break;
            }
        }
        current.ok_or_else(|| anyhow::anyhow!("no archives with a version"))
    }

    fn current_version_same(&mut self, prev: &str) -> Result<bool, Error> {
        // nightly's always changing
        if self.config.channel == Channel::Nightly {
            return Ok(false);
        }
        let prev_version = prev.split(' ').next().unwrap();

        let current = self.load_version(|filename| filename.starts_with("rustc-"))?;
        println!("current version: {current}");
        let current_rustc = current.split(' ').next().unwrap();
        self.current_version = Some(current_rustc.to_string());

        let current_cargo = self.load_version(|filename| filename.starts_with("cargo-"))?;
        println!("current cargo version: {current_cargo}");
        let current_cargo = current_cargo.split(' ').next().unwrap();
        self.current_cargo_version = Some(current_cargo.to_string());

        // The release process for beta looks like so:
        //
        // * Force push master branch to beta branch
        // * Send a PR to beta, updating release channel
        //
        // In the window between these two steps we don't actually have release
        // artifacts but this script may be run. Try to detect that case here if
        // the versions mismatch and panic. We'll try again later once that PR
        // has merged and everything should look good.
        if (current.contains("nightly") && !prev.contains("nightly"))
            || (current.contains("beta") && !prev.contains("beta"))
        {
            panic!(
                "looks like channels are being switched -- was this branch \
                    just created and has a pending PR to change the release \
                    channel?"
            );
        }

        Ok(prev_version == current_rustc)
    }

    /// Make sure this release comes with a minimum of components.
    ///
    /// Note that we already don't merge PRs in rust-lang/rust that don't
    /// build cargo, so this cannot realistically fail.
    fn assert_all_components_present(&self) -> Result<(), Error> {
        if self.config.channel != Channel::Nightly {
            return Ok(());
        }

        let mut components = Vec::new();
        for entry in self.dl_dir().read_dir()? {
            let name = entry?.file_name().into_string().unwrap();
            if name.contains("x86_64-unknown-linux-gnu") {
                components.push(name);
            }
        }

        assert!(components.iter().any(|s| s.starts_with("rustc-")));
        assert!(components.iter().any(|s| s.starts_with("rust-std-")));
        assert!(components.iter().any(|s| s.starts_with("cargo-")));
        // For now, produce nightlies even if these are missing.
        // assert!(components.iter().any(|s| s.starts_with("rustfmt-")));
        // assert!(components.iter().any(|s| s.starts_with("rls-")));
        // assert!(components.iter().any(|s| s.starts_with("clippy-")));

        Ok(())
    }

    fn download_artifacts(&mut self, rev: &str) -> Result<(), Error> {
        let dl = self.dl_dir();
        let _ = fs::remove_dir_all(&dl);
        fs::create_dir_all(&dl)?;

        run(self
            .aws_s3()
            .arg("cp")
            .arg("--recursive")
            .arg("--only-show-errors")
            .arg(self.s3_artifacts_url(&format!("{rev}/")))
            .arg(format!("{}/", dl.display())))?;

        let mut files = dl.read_dir()?;
        if files.next().is_none() {
            panic!(
                "appears that this rev doesn't have any artifacts, \
                    is this a stable/beta branch awaiting a PR?"
            );
        }

        // Delete residue signature/hash files. These may come around for a few
        // reasons:
        //
        // 1. We died halfway through before uploading the manifest, in which
        //    case we want to re-upload everything but we don't want to sign
        //    signatures.
        //
        // 2. We're making a stable release. The stable release is first signed
        //    with the dev key and then it's signed with the prod key later. We
        //    want the prod key to overwrite the dev key signatures.
        for file in dl.read_dir()? {
            let file = file?;
            let path = file.path();
            match path.extension().and_then(|s| s.to_str()) {
                // Delete signature/hash files...
                Some("asc") | Some("sha256") => {
                    fs::remove_file(&path)?;
                }
                _ => {}
            }
        }

        Ok(())
    }

    fn prune_unused_files(&self, shipped_files: &HashSet<PathBuf>) -> Result<(), Error> {
        for entry in std::fs::read_dir(self.dl_dir())? {
            let entry = entry?;
            if let Some(name) = entry.path().file_name() {
                let name = Path::new(name);
                if !shipped_files.contains(name) {
                    std::fs::remove_file(entry.path())?;
                    println!("pruned unused file {}", name.display());
                }
            }
        }

        Ok(())
    }

    fn publish_archive(&mut self) -> Result<(), Error> {
        let bucket = &self.config.upload_bucket;
        let dir = &self.config.upload_dir;
        let dst = format!("s3://{}/{}/{}/", bucket, dir, self.date);
        run(self
            .aws_s3()
            .arg("cp")
            .arg("--recursive")
            .arg("--only-show-errors")
            .arg("--metadata-directive")
            .arg("REPLACE")
            .arg("--cache-control")
            .arg("public")
            .arg("--storage-class")
            .arg(&self.config.storage_class)
            .arg(format!("{}/", self.dl_dir().display()))
            .arg(&dst))?;
        Ok(())
    }

    fn publish_docs(&mut self) -> Result<(), Error> {
        let (version, upload_dir) = match self.config.channel {
            Channel::Stable => {
                let vers = &self.current_version.as_ref().unwrap()[..];
                (vers, "stable")
            }
            Channel::Beta => ("beta", "beta"),
            Channel::Nightly => ("nightly", "nightly"),
        };

        // Pull out HTML documentation from one of the `rust-docs-*` tarballs.
        // For now we just arbitrarily pick x86_64-unknown-linux-gnu.
        let docs = self.work.join("docs");
        drop(fs::remove_dir_all(&docs));
        fs::create_dir_all(&docs)?;
        let target = "x86_64-unknown-linux-gnu";

        // Unpack the regular documentation tarball.
        let tarball_prefix = format!("rust-docs-{version}-{target}");
        let tarball = format!("{}.tar.gz", self.dl_dir().join(&tarball_prefix).display());
        let tarball_dir = format!("{tarball_prefix}/rust-docs/share/doc/rust/html");

        // The `m` flag touches all extracted files, therefore setting their modification time
        // to the current date. This will cause the sync to overwrite all remote files with the
        // local files.
        run(Command::new("tar")
            .arg("xfm")
            .arg(&tarball)
            .arg("--strip-components=6")
            .arg(&tarball_dir)
            .current_dir(&docs))?;

        // Construct path to rustc documentation.
        let tarball_prefix = format!("rustc-docs-{version}-{target}");
        let tarball = format!("{}.tar.gz", self.dl_dir().join(&tarball_prefix).display());

        // Only create and unpack rustc docs if artefacts include tarball.
        if Path::new(&tarball).exists() {
            let rustc_docs = docs.join("nightly-rustc");
            fs::create_dir_all(&rustc_docs)?;

            // Construct the path that contains the documentation inside the tarball.
            let tarball_dir_base = format!("{tarball_prefix}/rustc-docs/share/doc/rust/html");

            // NOTE: The following logic is to accommodate the 2 latest `rustc-docs` structures:
            // - New path: `share/doc/rust/html/rustc-docs/...`
            // - Old path (fallback): `share/doc/rust/html/rustc/...`
            let mut tarball_dir = None;
            for subdir in ["rustc-docs", "rustc"] {
                let candidate = format!("{tarball_dir_base}/{subdir}");
                if Command::new("tar")
                    .arg("tf")
                    .arg(&tarball)
                    .arg(&candidate)
                    .current_dir(&rustc_docs)
                    .output()?
                    .status
                    .success()
                {
                    // The candidate directory exists in the tarball.
                    tarball_dir = Some(candidate);
                    break;
                }
            }
            let Some(tarball_dir) = tarball_dir else {
                anyhow::bail!("could not find the rustc documentation in the tarball");
            };
            // Unpack the rustc documentation into the new directory.
            // Touch all files as well (see above for why).
            run(Command::new("tar")
                .arg("xfm")
                .arg(&tarball)
                .arg("--strip-components=7")
                .arg(&tarball_dir)
                .current_dir(&rustc_docs))?;
        }

        // Upload this to `/doc/$channel`
        let bucket = &self.config.upload_bucket;
        let dst = format!("s3://{bucket}/doc/{upload_dir}/");
        run(self
            .aws_s3()
            .arg("sync")
            .arg("--storage-class")
            .arg(&self.config.storage_class)
            .arg("--delete")
            .arg("--only-show-errors")
            .arg(format!("{}/", docs.display()))
            .arg(&dst))?;
        self.invalidate_docs(upload_dir)?;

        // Stable artifacts also go to `/doc/$version/
        if upload_dir == "stable" {
            let dst = format!("s3://{bucket}/doc/{version}/");
            run(self
                .aws_s3()
                .arg("sync")
                .arg("--storage-class")
                .arg(&self.config.storage_class)
                .arg("--delete")
                .arg("--only-show-errors")
                .arg(format!("{}/", docs.display()))
                .arg(&dst))?;
            self.invalidate_docs(version)?;
        }

        Ok(())
    }

    fn invalidate_docs(&self, dir: &str) -> Result<(), Error> {
        self.invalidate_cloudfront(
            &self.config.cloudfront_doc_id,
            &[if dir == "stable" {
                "/*".into()
            } else {
                format!("/{dir}/*")
            }],
        )
    }

    fn publish_release(&mut self) -> Result<(), Error> {
        let bucket = &self.config.upload_bucket;
        let dir = &self.config.upload_dir;
        let dst = format!("s3://{bucket}/{dir}/");
        run(self
            .aws_s3()
            .arg("cp")
            .arg("--recursive")
            .arg("--only-show-errors")
            .arg("--storage-class")
            .arg(&self.config.storage_class)
            .arg(format!("{}/", self.dl_dir().display()))
            .arg(&dst))?;
        Ok(())
    }

    fn invalidate_releases(&self) -> Result<(), Error> {
        // The following paths need to be added as surrogate keys to the Fastly service, otherwise
        // they won't be invalidated. See the following pull request for an example:
        // https://github.com/rust-lang/simpleinfra/pull/295
        let paths = ["/dist/*".into()];

        self.invalidate_all_cdns(&paths)
    }

    fn invalidate_manifests_txt(&self) -> Result<(), Error> {
        self.invalidate_all_cdns(&["/manifests.txt".into()])
    }

    fn invalidate_all_cdns(&self, paths: &[String]) -> Result<(), Error> {
        self.invalidate_cloudfront(&self.config.cloudfront_static_id, paths)?;
        self.invalidate_fastly(paths)?;

        Ok(())
    }

    fn invalidate_cloudfront(&self, distribution_id: &str, paths: &[String]) -> Result<(), Error> {
        if self.config.skip_cloudfront_invalidations {
            println!();
            println!("WARNING! Skipped CloudFront invalidation of: {paths:?}");
            println!("Unset PROMOTE_RELEASE_SKIP_CLOUDFRONT_INVALIDATIONS if you're in production");
            println!();
            return Ok(());
        }

        let json = serde_json::json!({
            "Paths": {
                "Items": paths,
                "Quantity": paths.len(),
            },
            "CallerReference": format!("rct-{}", rand::random::<u64>()),
        })
        .to_string();
        let dst = self.work.join("payload.json");
        std::fs::write(&dst, json.as_bytes())?;

        let mut cmd = Command::new("aws");
        run(cmd
            .arg("cloudfront")
            .arg("create-invalidation")
            .arg("--invalidation-batch")
            .arg(format!("file://{}", dst.display()))
            .arg("--distribution-id")
            .arg(distribution_id))?;

        Ok(())
    }

    fn invalidate_fastly(&self, paths: &[String]) -> Result<(), Error> {
        // Fastly invalidations are opt-in while we test the integration
        // Set PROMOTE_RELEASE_INVALIDATE_FASTLY=1 to enable them
        if !self.config.invalidate_fastly {
            return Ok(());
        }

        let mut fastly = match self.config.fastly() {
            Some(fastly) => fastly,
            None => {
                println!();
                println!("WARNING! Skipped Fastly invalidation of: {paths:?}");
                println!(
                    "Set PROMOTE_RELEASE_FASTLY_API_TOKEN and PROMOTE_RELEASE_FASTLY_SERVICE_ID if you want to invalidate Fastly"
                );
                println!();
                return Ok(());
            }
        };

        for path in paths {
            fastly.purge(path)?;
        }

        Ok(())
    }

    fn update_manifests_txt(&self) -> Result<(), Error> {
        // Updating the manifests.txt file can fail if another release process is modifying it at
        // the same time. Retry the update multiple times with a randomized delay to avoid stepping
        // on the other release processes's toes.
        let mut attempts = 0;
        loop {
            match self.attempt_update_manifests_txt() {
                Ok(()) => break,
                Err(err) if attempts > 20 => return Err(err),
                Err(_) => {
                    eprintln!("warning: failed to update manifests.txt, retrying...");
                    attempts += 1;

                    let delay = rand::random_range(1..10);
                    std::thread::sleep(Duration::from_secs(delay));
                }
            }
        }
        Ok(())
    }

    fn attempt_update_manifests_txt(&self) -> Result<(), Error> {
        #[derive(Deserialize)]
        struct GetResult {
            #[serde(rename = "ETag")]
            etag: String,
        }

        let mut manifest = NamedTempFile::new()?;
        let get = run(self
            .aws_s3api()
            .arg("get-object")
            .args(["--bucket", &self.config.upload_bucket])
            .args(["--key", "manifests.txt"])
            .arg(manifest.path())
            .stdout(Stdio::piped())
            // Ignore stderr, as it might include a "not found" error if the file is not present.
            // That error is being handled below by uploading a brand new file, so showing it in
            // the logs is just confusing noise. Any authentication/permission error will be
            // encountered at the upload stage anyway.
            .stderr(Stdio::null()));
        let (conditional_header, conditional_value) = match get {
            Ok(output) => (
                "--if-match",
                serde_json::from_slice::<GetResult>(&output.stdout)?.etag,
            ),
            // If the GET failed assume the file doesn't exist, and we need to upload a new one.
            // Setting the If-None-Match header to * will fail the request if the file exists.
            Err(_) => ("--if-none-match", "*".to_string()),
        };

        // Append the new item at the end of the manifest.
        manifest.seek(SeekFrom::End(0))?;

        let upload_addr = self
            .config
            .upload_addr
            .trim_start_matches("https://")
            .trim_start_matches("http://");

        // Stable and beta releases include multiple manifests for the same release. Make sure to
        // write all of them in manifests.txt.
        for entry in self.dl_dir().read_dir()? {
            let os_name = entry?.file_name();
            let name = os_name.to_str().expect("non utf-8 file");
            if name.starts_with("channel-rust-") && name.ends_with(".toml") {
                manifest.write_all(
                    format!(
                        "{upload_addr}/{}/{}/{name}\n",
                        self.config.upload_dir, self.date,
                    )
                    .as_bytes(),
                )?;
            }
        }

        run(self
            .aws_s3api()
            .arg("put-object")
            .arg("--body")
            .arg(manifest.path())
            .args(["--bucket", &self.config.upload_bucket])
            .args(["--key", "manifests.txt"])
            .args(["--content-type", "text/plain"])
            // Fail the request if the manifest was already modified by something else (for
            // example, another release running in parallel).
            .args([conditional_header, &conditional_value]))?;

        Ok(())
    }

    fn tag_release(&mut self, rustc_commit: &str, signer: &mut Signer) -> Result<(), Error> {
        if self.config.channel != Channel::Stable {
            // We don't tag non-stable releases
            return Ok(());
        }

        let mut github = if let Some(github) = self.config.github() {
            github
        } else {
            eprintln!("Skipping tagging - GitHub credentials not configured");
            return Ok(());
        };

        if let Some(rustc_repo) = self.config.rustc_tag_repository.clone() {
            let rustc_version = self.current_version.clone().expect("has current version");
            self.tag_repository(
                signer,
                &mut github,
                &rustc_repo,
                rustc_commit,
                &rustc_version,
            )?;

            // Once we've tagged rustc, kick off a thanks workflow run.
            github
                .token("rust-lang/thanks")?
                .workflow_dispatch("ci.yml", "main")?;

            if let Some(cargo_repo) = self.config.cargo_tag_repository.clone() {
                let cargo_version = self
                    .current_cargo_version
                    .clone()
                    .expect("has current cargo version");
                let cargo_commit = match github
                    .token(&rustc_repo)?
                    .read_file(Some(rustc_commit), "src/tools/cargo")?
                {
                    github::GitFile::Submodule { sha } => sha,
                    github::GitFile::File { .. } => {
                        anyhow::bail!("src/tools/cargo is expected to be a submodule")
                    }
                };
                self.tag_repository(
                    signer,
                    &mut github,
                    &cargo_repo,
                    &cargo_commit,
                    &cargo_version,
                )?;
            }
        }

        Ok(())
    }

    fn tag_repository(
        &mut self,
        signer: &mut Signer,
        github: &mut Github,
        repository: &str,
        commit: &str,
        version: &str,
    ) -> Result<(), Error> {
        let tag_name = version.to_owned();
        let username = "rust-lang/promote-release";
        let email = "release-team@rust-lang.org";
        let (message, timestamp) = signer.git_signed_tag(
            commit,
            &tag_name,
            username,
            email,
            &format!("{version} release"),
        )?;

        github.token(repository)?.tag(CreateTag {
            commit,
            tag_name: &tag_name,
            message: &message,
            tagger_name: username,
            tagger_email: email,
            timestamp,
        })?;

        Ok(())
    }

    fn blog_and_discourse(&mut self) -> Result<(), Error> {
        if self.config.channel != Channel::Stable {
            eprintln!("Skipping blogging -- not on stable");
            return Ok(());
        }

        let mut github = if let Some(github) = self.config.github() {
            github
        } else {
            eprintln!("Skipping blogging - GitHub credentials not configured");
            return Ok(());
        };
        let mut discourse = if let Some(discourse) = self.config.discourse() {
            discourse
        } else {
            eprintln!("Skipping blogging - Discourse credentials not configured");
            return Ok(());
        };
        let repository_for_blog = if let Some(repo) = &self.config.blog_repository {
            repo.as_str()
        } else {
            eprintln!("Skipping blogging - blog repository not configured");
            return Ok(());
        };

        if self.config.scheduled_release_date.is_some() {
            // If the release is scheduled for some date, then we treat it as dev-static stable and
            // call the relevant functions...
            let version = self.current_version.as_ref().expect("has current version");
            let internals_contents = if let Some(contents) = self
                .config
                .stable_dev_static_blog_contents(version, &self.date, false, None)
            {
                contents
            } else {
                eprintln!("Skipping internals - insufficient information to create blog post");
                return Ok(());
            };

            let announcements_category = 18;
            let internals_url = discourse.create_topic(
                announcements_category,
                &format!("Rust {version} pre-release testing"),
                &internals_contents,
            )?;
            let blog_contents = if let Some(contents) = self.config.stable_dev_static_blog_contents(
                version,
                &self.date,
                true,
                Some(&internals_url),
            ) {
                contents
            } else {
                eprintln!("Skipping blogging - insufficient information to create blog post");
                return Ok(());
            };

            let mut token = github.token(repository_for_blog)?;

            // Open a PR, to have audit trail for the post, and also so that we don't have to go
            // around branch protections and the merge queue.
            let branch = format!("{version}-prerelease-blog-post");

            // Step 1: figure out main branch SHA
            let base_sha = token.get_ref("heads/main")?;

            // Step 2: create branch to push to
            token.create_ref(&branch, &base_sha)?;

            // Step 3: push the post to the branch
            token.create_file(
                &branch,
                &format!("content/inside-rust/{version}-prerelease.md"),
                &blog_contents,
            )?;

            // Step 4: open a PR from the branch
            let pr = token.create_pr(
                "main",
                &branch,
                &format!("Pre-release testing post for {version}"),
                r#"This PR contains pre-release testing announcement for Rust release {version}.

It was created automatically by the `promote-release` tool."#,
            )?;

            // Step 5: merge the PR
            token.merge_pr(pr)?;
        } else if let Some(pr) = self.config.blog_pr {
            let mut token = github.token(repository_for_blog)?;

            let before_merge = token.latest_github_pages()?;

            // Otherwise, if we're passed a blog PR number, then we will try to merge that PR.
            //
            // We also post to Discourse with a release announcement once the PR is merged.
            let version = self.current_version.as_ref().expect("has current version");
            if let Err(e) = token.merge_pr(pr) {
                eprintln!("Failed to merge PR: {e:?}");
                return Ok(());
            }

            // Wait for a new deployment of the PR.
            loop {
                let now = token.latest_github_pages()?;
                // If no such build exists, then we also need to wait -- we only provide complete
                // builds here.
                if now.is_none() || before_merge == now {
                    println!("Waiting for GitHub pages deployment of blog (latest: {now:?})");
                    // Wait for a new deployment after merging the blog.
                    std::thread::sleep(Duration::from_secs(33));
                } else {
                    break;
                }
            }

            // users.rust-lang.org has announcements as the 6th category:
            //
            // https://users.rust-lang.org/c/announcements/6
            let announcements_category = 6;
            let date = crate::current_date();
            discourse.create_topic(
                announcements_category,
                &format!("Rust {version}"),
                &format!("https://blog.rust-lang.org/{date}/Rust-{version}.html"),
            )?;
        }

        Ok(())
    }

    fn dl_dir(&self) -> PathBuf {
        self.work.join("dl")
    }

    fn real_manifest_dir(&self) -> PathBuf {
        self.work.join("manifests")
    }

    fn smoke_manifest_dir(&self) -> PathBuf {
        self.work.join("manifests-smoke")
    }

    fn s3_artifacts_url(&self, path: &str) -> String {
        format!(
            "s3://{}/{}/{}",
            self.config.download_bucket, self.config.download_dir, path,
        )
    }

    fn aws_s3(&self) -> Command {
        let mut cmd = Command::new("aws");

        // Allow using non-S3 backends with the AWS CLI.
        if let Some(url) = &self.config.s3_endpoint_url {
            cmd.arg("--endpoint-url");
            cmd.arg(url);
        }

        cmd.arg("s3");
        cmd
    }

    fn aws_s3api(&self) -> Command {
        let mut cmd = Command::new("aws");

        // Allow using non-S3 backends with the AWS CLI.
        if let Some(url) = &self.config.s3_endpoint_url {
            cmd.arg("--endpoint-url");
            cmd.arg(url);
        }

        cmd.arg("s3api");
        cmd
    }

    fn download_top_level_manifest(&mut self) -> Result<toml::Table, Error> {
        let url = format!(
            "{}/{}/channel-rust-{}.toml",
            self.config.upload_addr, self.config.upload_dir, self.config.channel
        );
        println!("downloading manifest from: {url}");

        Ok(self
            .download_file(&url)?
            .expect("manifest not found")
            .parse()?)
    }

    fn dated_manifest_exists(&mut self) -> Result<bool, Error> {
        let url = format!(
            "{}/{}/{}/channel-rust-{}.toml",
            self.config.upload_addr, self.config.upload_dir, self.date, self.config.channel,
        );
        println!("checking if manifest exists: {url}");

        Ok(self.download_file(&url)?.is_some())
    }

    fn download_file(&mut self, url: &str) -> Result<Option<String>, Error> {
        self.handle.reset();
        self.handle.get(true)?;
        self.handle.url(url)?;
        let mut result = Vec::new();
        {
            let mut t = self.handle.transfer();

            t.write_function(|data| {
                result.extend_from_slice(data);
                Ok(data.len())
            })?;
            t.perform()?;
        }
        match self.handle.response_code()? {
            200 => Ok(Some(String::from_utf8(result)?)),
            404 => Ok(None),
            other => anyhow::bail!("unexpected status code while fetching {}: {}", url, other),
        }
    }
}

fn run(cmd: &mut Command) -> Result<Output, Error> {
    println!("running {cmd:?}");
    let result = cmd.spawn()?.wait_with_output()?;
    if !result.status.success() {
        anyhow::bail!("failed command:{:?}\n:{}", cmd, result.status);
    }
    Ok(result)
}

fn current_date() -> jiff::fmt::strtime::Display<'static> {
    jiff::Timestamp::now()
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .date()
        .strftime("%Y/%m/%d")
}
