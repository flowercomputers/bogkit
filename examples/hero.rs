use bogkit::schema::{Codec, Declare, Events, Id, MapView, Schema, SearchView, Table};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Codec)]
struct User {
    username: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Codec)]
struct Channel {
    title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Codec)]
struct Message {
    channel: Id<Channel>,
    sender: Id<User>,
    content: String,
}

type Membership = (Id<User>, Id<Channel>);

#[derive(Schema)]
struct Chat {
    users: Table<Id<User>, User>,
    channels: Table<Id<Channel>, Channel>,
    messages: Events<Message>,
    /// The last message each member has seen, if any.
    seen: Table<Membership, Option<Id<Message>>>,

    #[view]
    latest: MapView<Id<Channel>, (Id<Message>, Message)>,
    #[view]
    unread: MapView<Membership, i64>,
    #[view]
    search: SearchView<Id<Message>>,
}

impl Declare for Chat {
    fn declare(b: &mut ChatBuilder) {
        b.messages.foreign_key(&b.channels, |m| m.channel);
        b.messages.foreign_key(&b.users, |m| m.sender);

        let by_channel = b.messages.entries().key_by(|(_, m)| m.channel);
        b.latest.define(&by_channel.max());

        // Each member's messages newer than the one they last saw.
        let cursors = b.seen.entries().key_by(|((_, channel), _)| *channel);
        let newer = by_channel
            .map(|(id, _)| *id)
            .join(&cursors, |_, id, (member, seen)| {
                (*member, Some(*id) > *seen)
            })
            .filter(|_, (_, unread)| *unread);
        b.unread
            .define(&newer.key_by(|(member, _)| *member).count());

        b.search.define(&b.messages.map(|m| m.content.clone()));
    }
}

fn main() -> bogkit::Result<()> {
    let db = Chat::memory().build()?;
    let (ada, bob, lobby) = db.write(|tx| {
        let ada = tx.users.insert(User {
            username: "ada".into(),
        })?;
        let bob = tx.users.insert(User {
            username: "bob".into(),
        })?;
        let lobby = tx.channels.insert(Channel {
            title: "lobby".into(),
        })?;
        tx.seen.upsert((bob, lobby), None)?;
        Ok((ada, bob, lobby))
    })?;
    let say = |text: &str| {
        db.write(|tx| {
            tx.messages.push(Message {
                channel: lobby,
                sender: ada,
                content: text.into(),
            })
        })
    };

    say("lunch at noon?")?;
    let pizza = say("pizza or noodles")?;

    db.read(|r| {
        assert_eq!(r.unread.get(&(bob, lobby))?, Some(2));
        assert_eq!(r.latest.get(&lobby)?.unwrap().0, pizza);
        assert_eq!(r.search.matching_all("pizza")?, [pizza]);
        Ok::<_, bogkit::Error>(())
    })?;

    // Bob reads the channel: one write, and the badge clears with it.
    db.write(|tx| tx.seen.upsert((bob, lobby), Some(pizza)))?;
    assert_eq!(db.read(|r| r.unread.get(&(bob, lobby)))?, None);
    Ok(())
}
