pub mod attach;
pub mod author;
pub mod post;

use core::slice::{Iter, IterMut};
use std::collections::HashMap;
use std::io::{Error, ErrorKind, Read, Write};

use author::Author;
use gam::Gam;
use post::Post;
use rkyv::{Archive, Deserialize, Serialize};

use crate::ui::VisualProperties;
use crate::{default_textview, now};

// TODO do better than just allocate lots!
pub const MAX_BYTES: usize = 65536;

/// A Dialogue is a generic representation of a series of Posts
/// This might represent a room, group, or direct-message conversation
#[derive(Archive, Serialize, Deserialize, Debug)]
pub struct Dialogue {
    /// A title of the Dialogue
    pub title: String,
    /// A time ordered sequence of posts in the Dialogue
    posts: Vec<Post>,
    /// An index of unique Author id's (internal)
    authors: HashMap<u16, Author>,
    /// A lookup on Author names
    author_lookup: HashMap<String, u16>,
    /// The timestamp on the most recent Post
    last_timestamp: u64,
    /// The id assigned to the most recent new Author
    last_author_id: u16,
}

impl Dialogue {
    /// Creates a new Dialogue with a single Author.
    /// Author id=0 is assigned to the user of this Chat App.
    pub fn new(title: &str) -> Self {
        let first_author_id = 0;
        let author = Author::new("me");
        let mut authors = HashMap::new();
        authors.insert(first_author_id, author);
        Self {
            title: title.to_string(),
            posts: Vec::<Post>::new(),
            authors,
            author_lookup: HashMap::<String, u16>::new(),
            last_timestamp: now(),
            last_author_id: first_author_id + 1,
        }
    }

    /// Add a new Post to the Dialogue
    ///
    /// TODO protect against Dialogue::MAX_BYTES overflow
    ///
    /// note: posts are sorted by timestamp, so:
    /// - `post_add` at beginning or end is fast (middle triggers a binary partition)
    /// - if adding multiple posts then add oldest/newest last!
    ///
    /// # Arguments
    ///
    /// * `author` - the name of the Author of the Post
    /// * `timestamp` - the timestamp of the Post
    /// * `text` - the text content of the Post
    /// * `attach_url` - a url of an attachment (image for example)
    /// * `vp` - the visual properties of the system - so that we can pre-compute the size extents of the post
    pub fn post_add(
        &mut self,
        author: &str,
        timestamp: u64,
        text: &str,
        _attach_url: Option<&str>,
        vp: Option<(&VisualProperties, &Gam)>,
    ) -> Result<(), Error> {
        match self.author_id(author) {
            Some(author_id) => {
                let mut new = Post::new(
                    author_id, timestamp, text, None, // TODO implement
                );
                if self.posts.len() == 0 {
                    self.posts.push(new);
                    return Ok(());
                }
                let new_ts = new.timestamp();
                let first_ts = self.posts.first().map_or(0, |p| p.timestamp());
                let last_ts = self.posts.last().map_or(0, |p| p.timestamp());
                log::trace!("{:?}", new);

                // compute the bounds for the post if visual properties are specified
                if let Some((vp, gam)) = vp {
                    let mut layout_bubble = default_textview(&new, false, vp);
                    log::debug!("Computing bounds on {:?}", layout_bubble);
                    if gam.bounds_compute_textview(&mut layout_bubble).is_ok() {
                        new.bounding_box = layout_bubble.bounds_computed;
                    }
                }

                if new_ts > last_ts {
                    log::info!("insert new post at end");
                    self.posts.push(new);
                } else if new_ts < first_ts {
                    log::info!("insert new post at start");
                    self.posts.insert(0, new);
                } else {
                    // insert a new post in the correct position
                    // OR replace an existing post with matching timestamp & author
                    let i = self.posts.partition_point(|p| p.timestamp() < new_ts);
                    let last = self.posts.len() - 1;
                    for n in i..last {
                        if let Some(old) = self.posts.get(n) {
                            if old.timestamp() == new_ts {
                                if old.author_id() == author_id {
                                    log::info!("replace matching post at {n}");
                                    self.posts[i] = new;
                                    break;
                                }
                            } else {
                                log::info!("insert new post at {n}");
                                self.posts.insert(n, new);
                                break;
                            }
                        }
                    }
                }
                Ok(())
            }
            None => Err(Error::new(ErrorKind::Other, "max authors exceeeded")),
        }
    }

    /// Returns Some(index) of a matching Post by Author and Timestamp, or None
    ///
    /// # Arguments
    ///
    /// * `timestamp` - the Post timestamp criteria
    /// * `author` - the Post Author criteria
    pub fn post_find(&self, author: &str, timestamp: u64) -> Option<usize> {
        if let Some(author_id) = self.author_lookup.get(author) {
            let i = self.posts.partition_point(|p| p.timestamp() < timestamp);
            let last = self.posts.len() - 1;
            for n in i..last {
                if let Some(post) = self.posts.get(n) {
                    if post.timestamp() == timestamp {
                        if post.author_id() == *author_id {
                            return Some(n);
                        }
                    } else {
                        break;
                    }
                }
            }
        }
        None
    }

    /// Return Some<Post> by index in the Dialogue, or None.
    ///
    /// # Arguments
    ///
    /// * `index` - the index of the required Post
    pub fn post_get(&self, index: usize) -> Option<&Post> { self.posts.get(index) }

    /// Return the index of the most recent Post in the Dialogue
    pub fn post_last(&self) -> Option<usize> {
        if self.posts.len() == 0 { None } else { Some(self.posts.len() - 1) }
    }

    /// Return a slice of posts
    pub fn posts_as_slice(&self) -> &[Post] { &self.posts }

    pub fn posts_as_slice_mut(&mut self) -> &mut [Post] { &mut self.posts }

    /// Return an iterator over the Dialogue Posts (oldest first)
    pub fn posts(&self) -> Iter<Post> { return self.posts.iter(); }

    /// Return a mut iterator over the Dialogue Posts (oldest first)
    pub fn posts_mut(&mut self) -> IterMut<Post> { return self.posts.iter_mut(); }

    /// Return Some<Author> by id, or None.
    ///
    /// # Arguments
    ///
    /// * `id` - the index of the required Author
    pub fn author(&self, id: u16) -> Option<&Author> { self.authors.get(&id) }

    /// Return Some<author_id> by Author name, or None.
    ///
    /// # Arguments
    ///
    /// * `author` - the (external) name of the Author
    pub fn author_id(&mut self, author: &str) -> Option<u16> {
        match self.author_lookup.get(author) {
            Some(id) => Some(*id),
            None => {
                if let Some(id) = self.author_id_next() {
                    self.authors.insert(id, Author::new(author));
                    self.author_lookup.insert(author.to_string(), id);
                    Some(id)
                } else {
                    None
                }
            }
        }
    }

    /// Assign and Return Some<author_id>, or None
    fn author_id_next(&mut self) -> Option<u16> {
        if self.last_author_id < u16::max_value() {
            self.last_author_id += 1;
            Some(self.last_author_id)
        } else {
            None
        }
    }

    /// Replace the stored record with this Dialogue and return its length in bytes.
    ///
    /// `delete` removes the old record and `create` opens a new, empty one. Neither is called if the
    /// Dialogue is too large to store.
    pub(crate) fn save<K: Write>(
        &self,
        delete: impl FnOnce() -> Result<(), Error>,
        create: impl FnOnce() -> Result<K, Error>,
    ) -> Result<usize, Error> {
        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(self)
            .map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
        if bytes.len() > MAX_BYTES {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("Dialogue is {} bytes, the limit is {}", bytes.len(), MAX_BYTES),
            ));
        }
        // a PddbKey cannot be truncated: a shorter archive would keep the old tail, where rkyv looks
        // for the root
        match delete() {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => (),
        }
        create()?.write_all(&bytes)?;
        Ok(bytes.len())
    }

    /// Read a whole Dialogue. A record that fails validation is an `InvalidData` error.
    pub(crate) fn read_from<R: Read>(reader: &mut R) -> Result<Dialogue, Error> {
        let mut bytes = Vec::<u8>::new();
        reader.take((MAX_BYTES + 2) as u64).read_to_end(&mut bytes)?;
        let mut aligned = rkyv::util::AlignedVec::<16>::with_capacity(bytes.len());
        aligned.extend_from_slice(&bytes);
        let archive = rkyv::access::<ArchivedDialogue, rkyv::rancor::Error>(&aligned)
            .map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))?;
        rkyv::deserialize::<Dialogue, rkyv::rancor::Error>(archive)
            .map_err(|e| Error::new(ErrorKind::InvalidData, e.to_string()))
    }
}

/// True if a failed open or read means that there is no usable record, false if it may work later.
pub(crate) fn no_usable_record(e: &Error) -> bool {
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidData)
}

#[cfg(test)]
mod save_tests {
    use std::cell::RefCell;

    use super::*;

    /// PDDB_BUF_DATA_LEN, which is private to the pddb crate
    const IPC_CAP: usize = 4072;

    /// One record that behaves like a key in the PDDB.
    struct Store(RefCell<Option<Vec<u8>>>);

    /// Like a PddbKey, moves at most one IPC buffer in each call and never shortens the record.
    struct Key<'a> {
        store: &'a Store,
        pos: usize,
    }

    impl Store {
        fn new() -> Self { Self(RefCell::new(None)) }

        fn delete(&self) -> Result<(), Error> {
            self.0.borrow_mut().take().map(|_| ()).ok_or(ErrorKind::NotFound.into())
        }

        fn create(&self) -> Result<Key<'_>, Error> {
            self.0.borrow_mut().get_or_insert_with(Vec::new);
            Ok(Key { store: self, pos: 0 })
        }

        fn save(&self, dialogue: &Dialogue) -> Result<usize, Error> {
            dialogue.save(|| self.delete(), || self.create())
        }

        fn load(&self) -> Result<Dialogue, Error> {
            if self.0.borrow().is_none() {
                return Err(ErrorKind::NotFound.into());
            }
            Dialogue::read_from(&mut Key { store: self, pos: 0 })
        }
    }

    impl Write for Key<'_> {
        fn write(&mut self, buf: &[u8]) -> Result<usize, Error> {
            let mut record = self.store.0.borrow_mut();
            let data = record.as_mut().ok_or(ErrorKind::BrokenPipe)?;
            let n = buf.len().min(IPC_CAP);
            if self.pos + n > data.len() {
                data.resize(self.pos + n, 0);
            }
            data[self.pos..self.pos + n].copy_from_slice(&buf[..n]);
            self.pos += n;
            Ok(n)
        }

        fn flush(&mut self) -> Result<(), Error> { Ok(()) }
    }

    impl Read for Key<'_> {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
            let record = self.store.0.borrow();
            let data = record.as_ref().ok_or(ErrorKind::BrokenPipe)?;
            let n = (data.len() - self.pos).min(buf.len()).min(IPC_CAP);
            buf[..n].copy_from_slice(&data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    fn dialogue(posts: u64, text: &str) -> Dialogue {
        let mut dialogue = Dialogue::new("test");
        for i in 0..posts {
            let author = if i % 2 == 0 { "alice" } else { "bob" };
            dialogue.post_add(author, 1_000_000 + i, &format!("{i} {text}"), None, None).unwrap();
        }
        dialogue
    }

    fn posts(dialogue: &Dialogue) -> Vec<(&str, u64, &str)> {
        dialogue
            .posts()
            .map(|p| (dialogue.author(p.author_id()).unwrap().name.as_str(), p.timestamp(), p.text()))
            .collect()
    }

    #[test]
    fn long_dialogue_is_saved_whole() {
        let store = Store::new();
        let long = dialogue(120, "a post of ordinary length");
        assert!(store.save(&long).unwrap() > IPC_CAP);
        assert_eq!(posts(&store.load().unwrap()), posts(&long));
    }

    #[test]
    fn shorter_dialogue_replaces_a_longer_one() {
        let store = Store::new();
        let long_len = store.save(&dialogue(120, "a post of ordinary length")).unwrap();
        let short = dialogue(1, "short");
        assert!(store.save(&short).unwrap() < long_len);
        assert_eq!(posts(&store.load().unwrap()), posts(&short));
    }

    #[test]
    fn refused_or_failed_save_leaves_the_stored_copy() {
        let store = Store::new();
        let stored = dialogue(3, "stored");
        store.save(&stored).unwrap();

        let too_large = dialogue(40, &"x".repeat(2000));
        assert_eq!(store.save(&too_large).unwrap_err().kind(), ErrorKind::InvalidData);
        assert_eq!(posts(&store.load().unwrap()), posts(&stored));

        let failed = dialogue(1, "new").save(|| Err(ErrorKind::Other.into()), || store.create());
        assert_eq!(failed.unwrap_err().kind(), ErrorKind::Other);
        assert_eq!(posts(&store.load().unwrap()), posts(&stored));
    }

    #[test]
    fn only_a_missing_or_damaged_record_is_given_up() {
        let store = Store::new();
        assert!(no_usable_record(&store.load().unwrap_err()));

        store.save(&dialogue(120, "a post of ordinary length")).unwrap();
        store.0.borrow_mut().as_mut().unwrap().truncate(IPC_CAP);
        assert!(no_usable_record(&store.load().unwrap_err()));

        store.save(&dialogue(1, "good")).unwrap();
        let mut key = Key { store: &store, pos: 0 };
        store.delete().unwrap();
        assert!(!no_usable_record(&Dialogue::read_from(&mut key).unwrap_err()));
    }
}
