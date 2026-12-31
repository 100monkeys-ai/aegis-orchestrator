//! The repositories in-process (libgit2) git calls work on: a tree's own,
//! opened by [`open_tree`] alone, and the one a call to a remote runs from.
//!
//! A fetch or a push of a working tree needs that tree's objects and refs,
//! and nothing else of it. `OwnRepository` is a bare repository in a
//! directory of its own that shares them and whose configuration is written
//! here, so the remote a call reaches is the one its caller names. The git
//! steps do the same in their script (`git_clone_executor`).

use std::io;
use std::os::unix::fs::{symlink, DirBuilderExt};
use std::path::{Path, PathBuf};

use git2::{Remote, Repository};

use crate::application::git_clone_executor::{address_for_log, server_of};
use crate::infrastructure::storage::local_host_provider::holds_link;

/// A bare repository beside a tree's, removed when dropped.
pub(crate) struct OwnRepository {
    dir: PathBuf,
    /// The tree's own `.git`.
    git: PathBuf,
    url: String,
}

/// What `path` itself is, a link not followed; `None` when there is nothing.
fn kind(path: &Path) -> io::Result<Option<std::fs::FileType>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta.file_type())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The `.git` of the tree at `tree`, by its real path. A tree whose
/// repository is not all its own (a `.git`, or a part of it libgit2 reads or
/// writes, that is a link or a file naming another place) is refused, and so
/// is one that takes objects from another repository. The storage
/// (`LocalHostStorageProvider`) moves no link into one.
fn own_git(tree: &Path) -> io::Result<PathBuf> {
    let git = tree.canonicalize()?.join(".git");
    let objects = git.join("objects");
    let mut whole = kind(&git.join("HEAD"))?.is_some_and(|k| k.is_file());
    for directory in [&git, &objects, &git.join("refs")] {
        whole &= kind(directory)?.is_some_and(|k| k.is_dir());
    }
    for file in [
        "config",
        "config.worktree",
        "index",
        "packed-refs",
        "shallow",
    ] {
        whole &= kind(&git.join(file))?.is_none_or(|k| k.is_file());
    }
    // A repository with this file has its refs, objects and settings in the
    // one the file names.
    whole &= kind(&git.join("commondir"))?.is_none();
    for folder in ["refs", "logs", "info"] {
        whole = whole && !holds_link(&git.join(folder))?;
    }
    if !whole {
        return Err(io::Error::other("the tree holds no repository of its own"));
    }

    let mut borrows = false;
    for entry in std::fs::read_dir(&objects)? {
        borrows |= entry?.file_type()?.is_symlink();
    }
    for part in ["info", "pack"] {
        borrows |= holds_link(&objects.join(part))?;
    }
    for file in ["alternates", "http-alternates"] {
        borrows |= kind(&objects.join("info").join(file))?.is_some();
    }
    if borrows {
        return Err(io::Error::other(
            "the tree takes objects from another place",
        ));
    }
    Ok(git)
}

/// Open the repository of the working tree at `tree`, for a call that reads
/// or writes its files, index or settings. Refused when a part of it is
/// somewhere else ([`own_git`]), and when its settings give its files another
/// folder than `tree`, or none: nothing here writes such a setting.
pub(crate) fn open_tree(tree: &Path) -> Result<Repository, git2::Error> {
    let git = own_git(tree).map_err(|e| git2::Error::from_str(&e.to_string()))?;
    let repo = Repository::open(&git)?;
    // Asked of the opened repository, which has read its settings by now and
    // keeps the folder it took from them.
    if repo.path() != git || repo.workdir() != git.parent() {
        return Err(git2::Error::from_str(
            "the tree's settings name another folder for its files",
        ));
    }
    Ok(repo)
}

impl OwnRepository {
    /// One sharing the objects and refs of the tree at `tree`, whose `origin`
    /// is `url`, a URL without user info. Refused as [`own_git`] refuses.
    pub(crate) fn beside(tree: &Path, url: &str) -> io::Result<Self> {
        let git = own_git(tree)?;
        let dir = std::env::temp_dir().join(format!("aegis-git-own-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let own = Self {
            dir,
            git,
            url: url.to_string(),
        };
        for shared in ["objects", "refs", "packed-refs"] {
            symlink(own.git.join(shared), own.dir.join(shared))?;
        }
        std::fs::copy(own.git.join("HEAD"), own.dir.join("HEAD"))?;
        if kind(&own.git.join("shallow"))?.is_some() {
            std::fs::copy(own.git.join("shallow"), own.dir.join("shallow"))?;
        }
        std::fs::write(
            own.dir.join("config"),
            format!(
                "[core]\n\trepositoryformatversion = 0\n\tbare = true\n\
                 [remote \"origin\"]\n\turl = \"{}\"\n\
                 \tfetch = +refs/heads/*:refs/remotes/origin/*\n",
                url.replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n")
            ),
        )?;
        Ok(own)
    }

    /// Open it without the tree's list of shallow commits, for reading what
    /// each commit itself says.
    pub(crate) fn open_unshallowed(&self) -> Result<Repository, git2::Error> {
        match std::fs::remove_file(self.dir.join("shallow")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                Err(git2::Error::from_str(&e.to_string()))
            }
            _ => self.open(),
        }
    }

    pub(crate) fn open(&self) -> Result<Repository, git2::Error> {
        Repository::open_bare(&self.dir)
    }

    /// `origin`, refused when libgit2 resolved it to any address but the
    /// caller's.
    pub(crate) fn remote<'r>(&self, repo: &'r Repository) -> Result<Remote<'r>, git2::Error> {
        let remote = repo.find_remote("origin")?;
        let pushed_to = remote.pushurl()?.map(str::to_string);
        if remote.url()? != self.url || pushed_to.is_some_and(|to| to != self.url) {
            return Err(git2::Error::from_str(
                "this node's git settings send the repository's address elsewhere",
            ));
        }
        tracing::info!(remote = %address_for_log(&self.url), "a git call uses its remote");
        Ok(remote)
    }

    /// Give the tree the list of shallow commits a fetch left here.
    pub(crate) fn keep_shallow(&self) -> io::Result<()> {
        let (ours, theirs) = (self.dir.join("shallow"), self.git.join("shallow"));
        if kind(&ours)?.is_some() {
            let step = self
                .git
                .join(format!("shallow.{}", uuid::Uuid::new_v4().simple()));
            std::fs::copy(&ours, &step)?;
            std::fs::rename(&step, &theirs)
        } else if kind(&theirs)?.is_some() {
            std::fs::remove_file(&theirs)
        } else {
            Ok(())
        }
    }
}

impl Drop for OwnRepository {
    fn drop(&mut self) {
        // Removes the links, never what they name.
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Refuse a request for a credential from any server but `server`, the one
/// it is for ([`server_of`]). It sees the address libgit2 asks with, which
/// after a redirect by that server may still be the first one.
pub(crate) fn only_for(server: &Option<String>, asked: &str) -> Result<(), git2::Error> {
    if server_of(asked) == *server {
        return Ok(());
    }
    Err(git2::Error::from_str(
        "the credential is not for the server that asked for it",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_shares_objects_and_refs_and_keeps_its_own_settings() {
        let dirs = tempfile::tempdir().unwrap();
        let tree = Repository::init(dirs.path()).unwrap();
        let sig = git2::Signature::now("test", "test@example.invalid").unwrap();
        let empty = tree
            .find_tree(tree.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        let commit = tree
            .commit(Some("refs/heads/main"), &sig, &sig, "one", &empty, &[])
            .unwrap();
        tree.config()
            .unwrap()
            .set_str("url.https://other.example.invalid/.insteadOf", "https://")
            .unwrap();

        let url = "https://git.example.invalid/o/r.git";
        let own = OwnRepository::beside(dirs.path(), url).unwrap();
        let repo = own.open().unwrap();
        assert_eq!(repo.refname_to_id("refs/heads/main").unwrap(), commit);
        assert_eq!(own.remote(&repo).unwrap().url().unwrap(), url);
        repo.reference("refs/remotes/origin/main", commit, true, "test")
            .unwrap();
        assert_eq!(
            tree.refname_to_id("refs/remotes/origin/main").unwrap(),
            commit,
            "a ref written through it is not the tree's"
        );

        let dir = own.dir.clone();
        drop(repo);
        drop(own);
        assert!(!dir.exists(), "it was not removed");
        assert_eq!(tree.refname_to_id("refs/heads/main").unwrap(), commit);
    }

    #[test]
    fn a_tree_whose_repository_is_elsewhere_is_refused() {
        let dirs = tempfile::tempdir().unwrap();
        let (real, tree) = (dirs.path().join("real"), dirs.path().join("tree"));
        Repository::init(&real).unwrap();
        std::fs::create_dir(&tree).unwrap();
        symlink(real.join(".git"), tree.join(".git")).unwrap();
        assert!(OwnRepository::beside(&tree, "https://git.example.invalid/r").is_err());
        assert!(OwnRepository::beside(&real, "https://git.example.invalid/r").is_ok());
    }

    /// ITEM-671: a tree that is open stays whole while its volume is in use:
    /// what the storage is asked to move meanwhile leaves the index in place.
    #[tokio::test]
    async fn an_open_trees_index_is_written_in_its_own_folder() {
        use crate::domain::storage::StorageProvider;
        use crate::infrastructure::storage::LocalHostStorageProvider;

        let dirs = tempfile::tempdir().unwrap();
        let (tree, beside) = (dirs.path().join("root/tree"), dirs.path().join("beside"));
        Repository::init(&tree).unwrap();
        std::fs::write(tree.join("README.md"), "one\n").unwrap();
        symlink(&beside, tree.join("link")).unwrap();
        let storage = LocalHostStorageProvider::new(dirs.path().join("root")).unwrap();

        let repo = open_tree(&tree).unwrap();
        let moved = storage.rename("/tree/link", "/tree/.git/index").await;
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("README.md")).unwrap();
        index.write().unwrap();

        assert!(
            kind(&beside).unwrap().is_none(),
            "the index was written elsewhere"
        );
        assert!(moved.is_err(), "the link was moved");
        let written = kind(&tree.join(".git/index")).unwrap();
        assert!(written.is_some_and(|k| k.is_file()));
    }

    #[test]
    fn a_credential_answers_its_own_server_alone() {
        let server = server_of("https://git.example.invalid/o/r.git");
        assert!(only_for(&server, "https://git.example.invalid/o/r.git").is_ok());
        for other in [
            "https://other.example.invalid/o/r.git",
            "http://git.example.invalid/o/r.git",
            "https://git.example.invalid:8443/o/r.git",
        ] {
            assert!(only_for(&server, other).is_err(), "{other}");
        }
    }
}
