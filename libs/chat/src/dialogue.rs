pub mod attach;
pub mod author;
pub mod post;

use core::slice::{Iter, IterMut};
use std::collections::HashMap;
use std::io::{Error, ErrorKind};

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
                    let start = self.posts.partition_point(|p| p.timestamp() < new_ts);
                    let end = self.posts.partition_point(|p| p.timestamp() <= new_ts);
                    match (start..end).find(|&n| self.posts[n].author_id() == author_id) {
                        Some(n) => {
                            log::info!("replace matching post at {n}");
                            self.posts[n] = new;
                        }
                        None => {
                            log::info!("insert new post at {end}");
                            self.posts.insert(end, new);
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
        let author_id = *self.author_lookup.get(author)?;
        let start = self.posts.partition_point(|p| p.timestamp() < timestamp);
        let end = self.posts.partition_point(|p| p.timestamp() <= timestamp);
        (start..end).find(|&n| self.posts[n].author_id() == author_id)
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
}

#[cfg(test)]
mod tests {
    use super::Dialogue;

    fn texts(dialogue: &Dialogue) -> Vec<&str> { dialogue.posts().map(|p| p.text()).collect() }

    fn dialogue(posts: &[(&str, u64, &str)]) -> Dialogue {
        let mut dialogue = Dialogue::new("test");
        for (author, timestamp, text) in posts {
            dialogue.post_add(author, *timestamp, text, None, None).unwrap();
        }
        dialogue
    }

    #[test]
    fn post_between_the_last_two_is_inserted() {
        let d = dialogue(&[("alice", 10, "a"), ("alice", 30, "c"), ("bob", 20, "b")]);
        assert_eq!(texts(&d), ["a", "b", "c"]);
    }

    #[test]
    fn newest_post_is_replaced() {
        let d = dialogue(&[("alice", 10, "a"), ("bob", 20, "b"), ("bob", 20, "b again")]);
        assert_eq!(texts(&d), ["a", "b again"]);
    }

    #[test]
    fn replacement_leaves_other_authors_with_the_same_timestamp() {
        let d = dialogue(&[
            ("alice", 10, "a"),
            ("bob", 10, "b"),
            ("carol", 10, "c"),
            ("dave", 20, "d"),
            ("bob", 10, "b again"),
        ]);
        assert_eq!(texts(&d), ["a", "b again", "c", "d"]);
    }

    #[test]
    fn new_author_at_the_newest_timestamp_is_appended() {
        let d = dialogue(&[("alice", 10, "a"), ("bob", 20, "b"), ("carol", 20, "c")]);
        assert_eq!(texts(&d), ["a", "b", "c"]);
    }

    #[test]
    fn post_find_sees_every_post() {
        let d = dialogue(&[("alice", 10, "a"), ("bob", 20, "b"), ("carol", 20, "c")]);
        assert_eq!(d.post_find("alice", 10), Some(0));
        assert_eq!(d.post_find("bob", 20), Some(1));
        assert_eq!(d.post_find("carol", 20), Some(2));
        assert_eq!(d.post_find("alice", 20), None);
        assert_eq!(d.post_find("dave", 20), None);
    }
}
