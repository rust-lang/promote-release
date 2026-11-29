use crate::curl_helper::BodyExt;
use anyhow::Context;
use base64::prelude::{BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD, Engine as _};
use curl::easy::Easy;
use rsa::pkcs1::DecodeRsaPrivateKey;
use sha2::Digest;
use std::time::{Duration, SystemTime};

#[allow(clippy::large_enum_variant)]
enum GithubKey {
    App { key: rsa::RsaPrivateKey, id: u32 },
    Token(String),
}

pub(crate) struct Github {
    key: GithubKey,
    client: Easy,
}

pub(crate) struct RepositoryClient<'a> {
    client: &'a mut Easy,
    repo: String,
    token: String,
}

impl Github {
    pub(crate) fn from_app(key: &str, id: u32) -> Github {
        Github {
            key: GithubKey::App {
                key: rsa::RsaPrivateKey::from_pkcs1_pem(key).unwrap(),
                id,
            },
            client: Easy::new(),
        }
    }

    pub(crate) fn from_token(token: String) -> Github {
        Github {
            key: GithubKey::Token(token),
            client: Easy::new(),
        }
    }

    fn jwt(&self) -> String {
        let GithubKey::App { key, id } = &self.key else {
            panic!("cannot produce jwt in app");
        };
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let payload = serde_json::json! {{
            "iat": now - 10,
            "exp": now + 60,
            "iss": id,
        }};
        let header = r#"{"alg":"RS256","typ":"JWT"}"#;
        let payload = serde_json::to_string(&payload).unwrap();

        let signature = key
            .sign(
                rsa::pkcs1v15::Pkcs1v15Sign::new::<rsa::sha2::Sha256>(),
                &sha2::Sha256::new()
                    .chain_update(format!(
                        "{}.{}",
                        BASE64_URL_SAFE_NO_PAD.encode(header),
                        BASE64_URL_SAFE_NO_PAD.encode(&payload),
                    ))
                    .finalize(),
            )
            .unwrap();
        format!(
            "{}.{}.{}",
            BASE64_URL_SAFE_NO_PAD.encode(header),
            BASE64_URL_SAFE_NO_PAD.encode(&payload),
            BASE64_URL_SAFE_NO_PAD.encode(signature),
        )
    }

    fn start_jwt_request(&mut self) -> anyhow::Result<()> {
        self.client.reset();
        self.client.useragent("rust-lang/promote-release").unwrap();
        let mut headers = curl::easy::List::new();
        headers.append(&format!("Authorization: Bearer {}", self.jwt()))?;
        self.client.http_headers(headers)?;
        Ok(())
    }

    pub(crate) fn token(&mut self, repository: &str) -> anyhow::Result<RepositoryClient<'_>> {
        let token = if let GithubKey::Token(token) = &self.key {
            token.clone()
        } else {
            self.start_jwt_request()?;
            self.client.get(true)?;
            self.client.url(&format!(
                "https://api.github.com/repos/{repository}/installation"
            ))?;
            #[derive(serde::Deserialize)]
            struct InstallationResponse {
                id: u32,
            }
            let installation_id = self
                .client
                .without_body()
                .send_with_response::<InstallationResponse>()?
                .id;

            self.start_jwt_request()?;
            self.client.post(true)?;
            self.client.url(&format!(
                "https://api.github.com/app/installations/{installation_id}/access_tokens"
            ))?;
            #[derive(serde::Deserialize)]
            struct TokenResponse {
                token: String,
            }
            self.client
                .without_body()
                .send_with_response::<TokenResponse>()?
                .token
        };
        Ok(RepositoryClient {
            client: &mut self.client,
            repo: repository.to_owned(),
            token,
        })
    }
}

impl RepositoryClient<'_> {
    #[cfg(test)]
    pub(crate) fn from_pat<'a>(
        client: &'a mut Easy,
        token: &str,
        repository: &str,
    ) -> RepositoryClient<'a> {
        RepositoryClient {
            client,
            token: token.to_owned(),
            repo: repository.to_owned(),
        }
    }

    fn start_new_request(&mut self) -> anyhow::Result<()> {
        self.client.reset();
        self.client.useragent("rust-lang/promote-release")?;
        let mut headers = curl::easy::List::new();
        headers.append(&format!("Authorization: token {}", self.token))?;
        self.client.http_headers(headers)?;
        Ok(())
    }

    pub(crate) fn tag(&mut self, tag: CreateTag<'_>) -> anyhow::Result<()> {
        #[derive(Debug, serde::Serialize)]
        struct CreateTagInternal<'a> {
            tag: &'a str,
            message: &'a str,
            /// sha of the object being tagged
            object: &'a str,
            #[serde(rename = "type")]
            type_: &'a str,
            tagger: CreateTagTaggerInternal<'a>,
        }

        #[derive(Debug, serde::Serialize)]
        struct CreateTagTaggerInternal<'a> {
            name: &'a str,
            email: &'a str,
            date: String,
        }

        #[derive(serde::Deserialize)]
        struct CreatedTag {
            sha: String,
        }
        self.start_new_request()?;
        self.client.post(true)?;
        self.client.url(&format!(
            "https://api.github.com/repos/{repository}/git/tags",
            repository = self.repo,
        ))?;
        let request = CreateTagInternal {
            tag: tag.tag_name,
            message: tag.message,
            object: tag.commit,
            type_: "commit",
            tagger: CreateTagTaggerInternal {
                name: tag.tagger_name,
                email: tag.tagger_email,
                // ISO 8601 format
                date: tag.timestamp.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            },
        };
        let created = self
            .client
            .with_body(&request)
            .send_with_response::<CreatedTag>()
            .with_context(|| format!("tag request {request:?}"))?;

        self.create_ref(&format!("refs/tags/{}", tag.tag_name), &created.sha)?;

        Ok(())
    }

    /// Returns the SHA of the tip of this ref, if it exists.
    pub(crate) fn get_ref(&mut self, name: &str) -> anyhow::Result<String> {
        // This mostly exists to make sure the request is successful rather than
        // really checking the created ref (which we already know).
        #[derive(serde::Deserialize)]
        struct Reference {
            object: Object,
        }
        #[derive(serde::Deserialize)]
        struct Object {
            sha: String,
        }

        self.start_new_request()?;
        self.client.get(true)?;
        self.client.url(&format!(
            "https://api.github.com/repos/{repository}/git/ref/{name}",
            repository = self.repo,
        ))?;
        Ok(self
            .client
            .without_body()
            .send_with_response::<Reference>()?
            .object
            .sha)
    }

    pub(crate) fn create_ref(&mut self, name: &str, sha: &str) -> anyhow::Result<()> {
        // This mostly exists to make sure the request is successful rather than
        // really checking the created ref (which we already know).
        #[derive(serde::Deserialize)]
        struct CreatedTagRef {
            #[serde(rename = "ref")]
            #[allow(unused)]
            ref_: String,
        }
        #[derive(serde::Serialize)]
        struct CreateRefInternal<'a> {
            #[serde(rename = "ref")]
            name: &'a str,
            sha: &'a str,
        }

        self.start_new_request()?;
        self.client.post(true)?;
        self.client.url(&format!(
            "https://api.github.com/repos/{repository}/git/refs",
            repository = self.repo,
        ))?;
        self.client
            .with_body(CreateRefInternal { name, sha })
            .send_with_response::<CreatedTagRef>()?;

        Ok(())
    }

    pub(crate) fn update_ref(&mut self, name: &str, sha: &str, force: bool) -> anyhow::Result<()> {
        // This mostly exists to make sure the request is successful rather than
        // really checking the created ref (which we already know).
        #[derive(serde::Deserialize)]
        struct CreatedRef {
            #[serde(rename = "ref")]
            #[allow(unused)]
            ref_: String,
        }
        #[derive(serde::Serialize)]
        struct UpdateRefInternal<'a> {
            sha: &'a str,
            force: bool,
        }

        self.start_new_request()?;
        // We want curl to read the request body, so configure POST.
        self.client.post(true)?;
        // However, the actual request should be a PATCH request.
        self.client.custom_request("PATCH")?;
        self.client.url(&format!(
            "https://api.github.com/repos/{repository}/git/refs/{name}",
            repository = self.repo,
        ))?;
        self.client
            .with_body(UpdateRefInternal { sha, force })
            .send_with_response::<CreatedRef>()?;

        Ok(())
    }

    pub(crate) fn workflow_dispatch(&mut self, workflow: &str, branch: &str) -> anyhow::Result<()> {
        #[derive(serde::Serialize)]
        struct Request<'a> {
            #[serde(rename = "ref")]
            ref_: &'a str,
        }
        self.start_new_request()?;
        self.client.post(true)?;
        self.client.url(&format!(
            "https://api.github.com/repos/{repository}/actions/workflows/{workflow}/dispatches",
            repository = self.repo,
        ))?;

        self.client.with_body(Request { ref_: branch }).send()?;

        Ok(())
    }

    /// Note that this API *will* fail if the file already exists in this
    /// branch; we don't update existing files.
    pub(crate) fn create_file(
        &mut self,
        branch: &str,
        path: &str,
        content: &str,
    ) -> anyhow::Result<()> {
        #[derive(serde::Serialize)]
        struct Request<'a> {
            message: &'a str,
            content: &'a str,
            branch: &'a str,
        }
        self.start_new_request()?;
        self.client.put(true)?;
        self.client.url(&format!(
            "https://api.github.com/repos/{repository}/contents/{path}",
            repository = self.repo,
        ))?;
        self.client
            .with_body(Request {
                branch,
                message: "Creating file via promote-release automation",
                content: &BASE64_STANDARD.encode(content),
            })
            .send()?;
        Ok(())
    }

    /// Create a pull request and return its number.
    pub(crate) fn create_pr(
        &mut self,
        base: &str,
        head: &str,
        title: &str,
        body: &str,
    ) -> anyhow::Result<u32> {
        #[derive(serde::Serialize)]
        struct Request<'a> {
            head: &'a str,
            base: &'a str,
            title: &'a str,
            body: &'a str,
        }
        self.start_new_request()?;
        self.client.post(true)?;
        self.client.url(&format!(
            "https://api.github.com/repos/{repository}/pulls",
            repository = self.repo,
        ))?;

        #[derive(serde::Deserialize)]
        struct Response {
            number: u32,
        }

        let response = self
            .client
            .with_body(Request {
                base,
                head,
                title,
                body,
            })
            .send_with_response::<Response>()?;
        Ok(response.number)
    }

    /// Returns the last bors merge commit (SHA) which involved changes to the passed file path.
    pub(crate) fn merge_commit_for_file(
        &mut self,
        start: &str,
        path: &str,
    ) -> anyhow::Result<FullCommitData> {
        const MAX_COMMITS: usize = 200;
        const BORS_EMAIL: &str = "bors@rust-lang.org";

        let mut commit = start.to_string();
        let mut scanned_commits = 0;
        for _ in 0..MAX_COMMITS {
            scanned_commits += 1;

            self.start_new_request()?;
            self.client.get(true)?;
            self.client.url(&format!(
                "https://api.github.com/repos/{repo}/commits/{commit}",
                repo = self.repo
            ))?;

            let commit_data = self
                .client
                .without_body()
                .send_with_response::<FullCommitData>()?;

            // We pick the *first* parent commit to continue walking through the commit graph. In
            // a merge commit, the first parent is always the merge base (i.e. the master branch),
            // while the second parent is always the branch being merged in.
            //
            // This is important because we only want bors merge commits for branches merged into
            // Rust's master branch, not bors merge commits in subtrees being pulled in.
            let Some(parent) = &commit_data.parents.first() else {
                break;
            };
            commit.clone_from(&parent.sha);

            if commit_data.commit.author.email != BORS_EMAIL {
                continue;
            }
            if commit_data.files.iter().any(|f| f.filename == path) {
                return Ok(commit_data);
            }
        }

        anyhow::bail!(
            "Failed to find bors commit touching {path:?} in \
             start={start} ancestors (scanned {scanned_commits} commits)"
        );
    }

    /// Returns the contents of the file
    pub(crate) fn read_file(&mut self, sha: Option<&str>, path: &str) -> anyhow::Result<GitFile> {
        self.start_new_request()?;
        self.client.get(true)?;
        self.client.url(&format!(
            "https://api.github.com/repos/{repo}/contents/{path}{maybe_ref}",
            repo = self.repo,
            maybe_ref = sha.map(|s| format!("?ref={s}")).unwrap_or_default()
        ))?;
        self.client.without_body().send_with_response::<GitFile>()
    }

    /// Returns information about the current repository
    pub(crate) fn repository(&mut self) -> anyhow::Result<Repository> {
        self.start_new_request()?;
        self.client.get(true)?;
        self.client.url(&format!(
            "https://api.github.com/repos/{repo}",
            repo = self.repo,
        ))?;
        self.client
            .without_body()
            .send_with_response::<Repository>()
    }

    pub(crate) fn merge_pr(&mut self, pr: u32) -> anyhow::Result<()> {
        self.start_new_request()?;
        self.client.put(true)?;
        self.client.url(&format!(
            "https://api.github.com/repos/{repo}/pulls/{pr}/merge-async",
            repo = self.repo,
        ))?;

        #[derive(Debug, serde::Deserialize)]
        struct Details {
            #[serde(default)]
            uuid: Option<String>,
        }

        #[derive(Debug, serde::Deserialize)]
        struct MergePrResponse {
            status: String,
            details: Details,
        }

        // Asynchronously initialized the merge
        let resp = self
            .client
            .without_body()
            .send_with_response::<MergePrResponse>()?;
        let uuid = match resp.status.as_str() {
            "merged" | "enqueued" => {
                println!("PR #{pr} has already been merged or enqueued to the merge queue");
                return Ok(());
            }
            "pending" => {
                let Some(uuid) = resp.details.uuid else {
                    return Err(anyhow::anyhow!(
                        "Cannot get merge UUID for {} PR #{pr}: ({resp:?})",
                        self.repo
                    ));
                };
                uuid
            }
            status => {
                return Err(anyhow::anyhow!(
                    "Failed to merge {} PR #{pr}: {status} ({resp:?})",
                    self.repo
                ));
            }
        };

        // Wait until the merge is complete
        for _ in 0..100 {
            self.start_new_request()?;
            self.client.get(true)?;
            self.client.url(&format!(
                "https://api.github.com/repos/{repo}/pulls/{pr}/merge-async/{uuid}",
                repo = self.repo,
            ))?;
            let resp = self
                .client
                .without_body()
                .send_with_response::<MergePrResponse>()?;
            match resp.status.as_str() {
                "merged" => {
                    println!("PR #{pr} has been merged");
                    return Ok(());
                }
                "pending" | "enqueued" => {
                    println!("PR #{pr} is waiting to be merged, sleeping for 10s");
                    std::thread::sleep(Duration::from_secs(10));
                    continue;
                }
                status => {
                    return Err(anyhow::anyhow!(
                        "Failed to merge {} PR #{pr}: {status} ({resp:?})",
                        self.repo
                    ));
                }
            }
        }
        Err(anyhow::anyhow!(
            "Timed out waiting for merge of {} PR #{pr}",
            self.repo
        ))
    }

    /// Retrieve the last github pages deployed SHA
    ///
    /// Returns None if the latest build is not fully built.
    pub(crate) fn latest_github_pages(&mut self) -> anyhow::Result<Option<String>> {
        self.start_new_request()?;
        self.client.get(true)?;
        self.client.url(&format!(
            "https://api.github.com/repos/{repo}/pages/builds/latest",
            repo = self.repo,
        ))?;

        #[derive(serde::Deserialize)]
        struct Deployment {
            status: String,
            commit: String,
        }

        let resp = self
            .client
            .without_body()
            .send_with_response::<Deployment>()?;

        if resp.status != "built" {
            return Ok(None);
        }

        Ok(Some(resp.commit))
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum GitFile {
    File { encoding: String, content: String },
    Submodule { sha: String },
}

impl GitFile {
    pub(crate) fn submodule_sha(&self) -> &str {
        if let GitFile::Submodule { sha } = self {
            sha
        } else {
            panic!("{:?} not a submodule", self);
        }
    }

    pub(crate) fn content(&self) -> anyhow::Result<String> {
        if let GitFile::File { encoding, content } = self {
            assert_eq!(encoding, "base64");
            Ok(String::from_utf8(BASE64_STANDARD.decode(content.trim())?)?)
        } else {
            panic!("content() on {:?}", self);
        }
    }
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct Repository {
    pub(crate) default_branch: String,
}

#[derive(Copy, Clone)]
pub(crate) struct CreateTag<'a> {
    pub(crate) commit: &'a str,
    pub(crate) tag_name: &'a str,
    pub(crate) message: &'a str,
    pub(crate) tagger_name: &'a str,
    pub(crate) tagger_email: &'a str,
    pub(crate) timestamp: chrono::DateTime<chrono::Utc>,
}

#[derive(serde::Deserialize)]
pub(crate) struct FullCommitData {
    #[cfg_attr(not(test), allow(unused))]
    pub(crate) sha: String,
    pub(crate) parents: Vec<CommitParent>,
    pub(crate) commit: CommitCommit,
    pub(crate) files: Vec<CommitFile>,
}

#[derive(serde::Deserialize)]
pub(crate) struct CommitCommit {
    pub(crate) author: CommitAuthor,
}

#[derive(serde::Deserialize)]
pub(crate) struct CommitAuthor {
    pub(crate) email: String,
}

#[derive(serde::Deserialize)]
pub(crate) struct CommitFile {
    filename: String,
}

#[derive(serde::Deserialize)]
pub(crate) struct CommitParent {
    pub(crate) sha: String,
}
