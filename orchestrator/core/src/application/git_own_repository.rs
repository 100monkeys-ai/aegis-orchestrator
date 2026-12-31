//! The repositories in-process (libgit2) git calls work on: a tree's own,
//! made in a [`CloneFolder`] and opened by [`open_tree`] alone, and the one a
//! call to a remote runs from.
//!
//! A fetch or a push of a working tree needs that tree's objects and refs,
//! and nothing else of it. `OwnRepository` is a bare repository in a
//! directory of its own that shares them and whose configuration is written
//! here, so the remote a call reaches is the one its caller names. The git
//! steps do the same in their script (`git_clone_executor`).

use std::cell::RefCell;
use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, DirBuilderExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use git2::build::RepoBuilder;
use git2::{FetchOptions, Remote, Repository};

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
    if borrows {
        return Err(io::Error::other(BORROWS));
    }
    names_no_other_objects(&git)?;
    Ok(git)
}

const BORROWS: &str = "the tree takes objects from another place";

/// Refuse a `.git` with a file that names other folders to take objects from.
fn names_no_other_objects(git: &Path) -> io::Result<()> {
    for file in ["alternates", "http-alternates"] {
        if kind(&git.join("objects/info").join(file))?.is_some() {
            return Err(io::Error::other(BORROWS));
        }
    }
    Ok(())
}

/// Have `repo` load its object folders now, and refuse it when `git`, whose
/// objects it uses, names others. libgit2 reads `alternates` once, at the
/// first use of the objects, and keeps what it found; a file written after
/// this counts for nothing in `repo`.
fn load_objects(repo: &Repository, git: &Path) -> Result<(), git2::Error> {
    repo.odb()?;
    names_no_other_objects(git).map_err(|e| git2::Error::from_str(&e.to_string()))
}

/// The refusal to make a tree in a folder that holds anything.
const HOLDS_FILES: &str = "the repository's folder already holds files (a hidden .git counts), so nothing in it was changed and no tree was made; move or delete them, then refresh the repository";

/// The folder a tree is made in before it is the tree's: beside the tree's
/// own folder, where no path of the volume leads. [`Self::become_tree`] moves
/// it into place whole, so what a process that ended in the middle left is in
/// such a folder alone, never among a person's files, and the next one for
/// the same tree removes it. Removed when dropped before that.
pub(crate) struct CloneFolder {
    path: PathBuf,
}

impl CloneFolder {
    /// The folder for a tree at `tree`, not made yet. Refused when `tree`
    /// holds anything.
    pub(crate) fn beside(tree: &Path) -> io::Result<Self> {
        clear_cut_off_clones(tree)?;
        if !holds_nothing(tree)? {
            return Err(io::Error::other(HOLDS_FILES));
        }
        let (parent, mut name) = clone_folders_of(tree)?;
        name.push(uuid::Uuid::new_v4().simple().to_string());
        Ok(Self {
            path: parent.join(name),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Move the folder to `tree`, in one step of the host's, which refuses a
    /// `tree` that holds anything by then.
    pub(crate) fn become_tree(self, tree: &Path) -> io::Result<()> {
        std::fs::rename(&self.path, tree).map_err(|e| match e.raw_os_error() {
            // POSIX lets `rename` answer either.
            Some(libc::ENOTEMPTY | libc::EEXIST) => io::Error::other(HOLDS_FILES),
            _ => e,
        })
    }
}

impl Drop for CloneFolder {
    fn drop(&mut self) {
        // Not there once it is the tree's.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Where the [`CloneFolder`]s of `tree` are, and how the name of each begins.
fn clone_folders_of(tree: &Path) -> io::Result<(&Path, OsString)> {
    let (Some(parent), Some(tree)) = (tree.parent(), tree.file_name()) else {
        return Err(io::Error::other("the tree has no folder above it"));
    };
    let mut name = OsString::from(".");
    name.push(tree);
    name.push(".clone-");
    Ok((parent, name))
}

/// Remove each [`CloneFolder`] of `tree` that a process left behind. To be
/// called only by who makes the tree now: a live one's folder goes too.
pub(crate) fn clear_cut_off_clones(tree: &Path) -> io::Result<()> {
    let (parent, name) = clone_folders_of(tree)?;
    let entries = match std::fs::read_dir(parent) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_name().as_bytes().starts_with(name.as_bytes()) {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

/// Whether the folder at `path` is empty or not there.
fn holds_nothing(path: &Path) -> io::Result<bool> {
    match std::fs::read_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        entries => Ok(entries?.next().is_none()),
    }
}

/// Whether `tree` is a folder with nothing in it, as a clone that failed or
/// was cut off leaves it.
pub(crate) fn is_not_made_yet(tree: &Path) -> io::Result<bool> {
    Ok(tree.is_dir() && holds_nothing(tree)?)
}

/// Clone `url` into a new working tree at `tree`. Refused, with nothing
/// fetched, when the repository libgit2 made there is not all the tree's own,
/// as [`open_tree`] refuses one.
pub(crate) fn clone_tree(
    url: &str,
    tree: &Path,
    fetch: FetchOptions<'_>,
) -> Result<Repository, git2::Error> {
    clone_while(url, tree, fetch, || ())
}

/// [`clone_tree`], with `meanwhile` run once the tree's repository is made and
/// nothing is fetched yet.
fn clone_while<'a>(
    url: &str,
    tree: &Path,
    fetch: FetchOptions<'a>,
    meanwhile: impl Fn() + 'a,
) -> Result<Repository, git2::Error> {
    // Of an error answered in the callback git2 hands on the code alone.
    let refused = Rc::new(RefCell::new(None));
    let (at, refusal) = (tree.to_path_buf(), Rc::clone(&refused));
    let mut builder = RepoBuilder::new();
    builder.fetch_options(fetch);
    // Called with the repository the clone goes on to use, open and with no
    // object read yet.
    builder.remote_create(move |repo, name, url| {
        meanwhile();
        let own = own_git(&at)
            .map_err(|e| git2::Error::from_str(&e.to_string()))
            .and_then(|git| check_own(repo, &git));
        if let Err(e) = own {
            let answer = git2::Error::from_str(e.message());
            *refusal.borrow_mut() = Some(e);
            return Err(answer);
        }
        repo.remote(name, url)
    });
    let cloned = builder.clone(url, tree);
    let refusal = refused.borrow_mut().take();
    cloned.map_err(|e| refusal.unwrap_or(e))
}

/// Open the repository of the working tree at `tree`, for a call that reads
/// or writes its files, index or settings. Refused when a part of it is
/// somewhere else ([`own_git`]), and when its settings give its files another
/// folder than `tree`, or none: nothing here writes such a setting.
pub(crate) fn open_tree(tree: &Path) -> Result<Repository, git2::Error> {
    let git = own_git(tree).map_err(|e| git2::Error::from_str(&e.to_string()))?;
    open_own(&git)
}

/// Open `git`, the `.git` that [`own_git`] answered.
fn open_own(git: &Path) -> Result<Repository, git2::Error> {
    let repo = Repository::open(git)?;
    check_own(&repo, git)?;
    Ok(repo)
}

/// Refuse `repo`, just opened at `git`, when it took another folder than its
/// own for its files, refs, settings or objects.
fn check_own(repo: &Repository, git: &Path) -> Result<(), git2::Error> {
    // Asked of the opened repository, which has read its settings by now and
    // keeps the folder it took from them.
    if repo.path() != git || repo.workdir() != git.parent() {
        return Err(git2::Error::from_str(
            "the tree's settings name another folder for its files",
        ));
    }
    // The folder its refs, objects and settings are in: libgit2 reads
    // `commondir` at the opening alone and keeps the answer.
    if repo.commondir() != git {
        return Err(git2::Error::from_str(
            "the tree holds no repository of its own",
        ));
    }
    load_objects(repo, git)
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

    /// Open it. Refused when the tree names other objects by now.
    pub(crate) fn open(&self) -> Result<Repository, git2::Error> {
        let repo = Repository::open_bare(&self.dir)?;
        load_objects(&repo, &self.git)?;
        Ok(repo)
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

    /// A tree and another repository, which holds a blob the tree does not.
    fn a_tree_and_another(dirs: &Path) -> (PathBuf, PathBuf, git2::Oid) {
        let (tree, other) = (dirs.join("tree"), dirs.join("other"));
        Repository::init(&tree).unwrap();
        let blob = Repository::init(&other).unwrap().blob(b"other\n").unwrap();
        (tree, other.join(".git"), blob)
    }

    /// ITEM-680: `commondir` written after the check.
    #[test]
    fn a_repository_that_names_another_at_its_opening_is_refused() {
        let dirs = tempfile::tempdir().unwrap();
        let (tree, other, _) = a_tree_and_another(dirs.path());

        let git = own_git(&tree).unwrap();
        assert!(open_own(&git).is_ok());
        std::fs::write(git.join("commondir"), other.to_str().unwrap()).unwrap();

        assert!(open_own(&git).is_err());
    }

    /// ITEM-680: `alternates` written after the check.
    #[test]
    fn a_repository_that_names_other_objects_at_its_opening_is_refused() {
        let dirs = tempfile::tempdir().unwrap();
        let (tree, other, _) = a_tree_and_another(dirs.path());

        let git = own_git(&tree).unwrap();
        let own = OwnRepository::beside(&tree, "https://git.example.invalid/r").unwrap();
        std::fs::create_dir_all(git.join("objects/info")).unwrap();
        std::fs::write(
            git.join("objects/info/alternates"),
            other.join("objects").to_str().unwrap(),
        )
        .unwrap();

        assert!(open_own(&git).is_err(), "the tree's");
        assert!(own.open().is_err(), "the one beside it");
        assert!(own.open_unshallowed().is_err(), "the one beside it");
    }

    /// ITEM-680: `alternates` written once the repository is open.
    #[test]
    fn an_open_repository_reads_no_other_objects() {
        let dirs = tempfile::tempdir().unwrap();
        let (tree, other, blob) = a_tree_and_another(dirs.path());

        let opened = open_tree(&tree).unwrap();
        let own = OwnRepository::beside(&tree, "https://git.example.invalid/r").unwrap();
        let beside = own.open().unwrap();
        let info = tree.join(".git/objects/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(
            info.join("alternates"),
            other.join("objects").to_str().unwrap(),
        )
        .unwrap();

        assert!(opened.find_blob(blob).is_err(), "the tree's");
        assert!(beside.find_blob(blob).is_err(), "the one beside it");
    }

    /// ITEM-680: either file written while a clone is under way.
    #[test]
    fn a_clone_whose_tree_names_another_repository_is_refused() {
        let dirs = tempfile::tempdir().unwrap();
        let (source, other, _) = a_tree_and_another(dirs.path());
        let served = Repository::open(&source).unwrap();
        let sig = git2::Signature::now("test", "test@example.invalid").unwrap();
        let empty = served
            .find_tree(served.treebuilder(None).unwrap().write().unwrap())
            .unwrap();
        let commit = served
            .commit(Some("HEAD"), &sig, &sig, "one", &empty, &[])
            .unwrap();
        let url = source.to_str().unwrap();

        let plain = clone_tree(url, &dirs.path().join("plain"), FetchOptions::new()).unwrap();
        assert_eq!(plain.head().unwrap().target(), Some(commit));

        for (file, named) in [
            ("commondir", other.clone()),
            ("objects/info/alternates", other.join("objects")),
        ] {
            let tree = dirs.path().join("clone");
            let cloned = clone_while(url, &tree, FetchOptions::new(), || {
                std::fs::write(tree.join(".git").join(file), named.to_str().unwrap()).unwrap();
            });
            let refusal = cloned.map(|_| ()).expect_err(file);
            assert!(
                refusal.message().starts_with("the tree "),
                "{file}: the refusal does not say why: {refusal}"
            );
            assert!(
                !tree.join(".git").exists(),
                "{file}: the refused clone was left"
            );
        }
        assert!(
            Repository::open(&other).unwrap().is_empty().unwrap(),
            "a clone wrote to the other repository"
        );
    }

    /// ITEM-685: a tree made beside its folder takes the folder's place only
    /// while that is empty, and is removed when it cannot. What an earlier one
    /// left is cleared, and another tree's is not.
    #[test]
    fn a_tree_made_beside_its_folder_replaces_only_an_empty_one() {
        let dirs = tempfile::tempdir().unwrap();
        let tree = dirs.path().join("v");
        std::fs::create_dir(&tree).unwrap();
        for left in [".v.clone-1/.git/objects", ".w.clone-1/.git"] {
            std::fs::create_dir_all(dirs.path().join(left)).unwrap();
        }
        let names = || {
            let mut names: Vec<_> = std::fs::read_dir(dirs.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };

        let made = CloneFolder::beside(&tree).unwrap();
        assert_eq!(names(), [".w.clone-1", "v"]);
        Repository::init(made.path()).unwrap();
        std::fs::write(tree.join("notes.txt"), "a person's own\n").unwrap();
        let refused = made.become_tree(&tree).unwrap_err();
        assert!(
            refused.to_string().contains("already holds files"),
            "{refused}"
        );
        assert_eq!(names(), [".w.clone-1", "v"]);
        assert_eq!(
            std::fs::read_to_string(tree.join("notes.txt")).unwrap(),
            "a person's own\n"
        );
        assert!(CloneFolder::beside(&tree).is_err());

        std::fs::remove_file(tree.join("notes.txt")).unwrap();
        let made = CloneFolder::beside(&tree).unwrap();
        Repository::init(made.path()).unwrap();
        made.become_tree(&tree).unwrap();
        assert_eq!(names(), [".w.clone-1", "v"]);
        assert!(open_tree(&tree).is_ok());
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
