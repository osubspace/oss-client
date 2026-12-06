# Logging in

This page says what the client does with your name and password: when a password is sent,
saved, offered, cleared and deleted, what each refusal from a zone does, and what a
recording keeps. Where the password is stored is in
[encryption.md](encryption.md#remembered-passwords).

## Be careful with wrong passwords

**Many zones lock a name out after a few wrong passwords.** A name that is locked out is
refused every time, even with the right password, and billed zones often say only that they
are busy. Trying again while it is locked can make the lockout last longer.

So if a zone says your password is wrong, check it before trying again. If it says it is
busy straight after a wrong password, wait a while before the next try.

The client is built not to add wrong tries of its own:

- Play with an empty password box, or one of nothing but spaces, sends nothing, and an empty
  `--password` is refused. A zone counts an empty password as a wrong try.
- It never sends a password the zone refused as wrong a second time by itself. The password
  box empties, and only what you type next is sent.
- A saved password the zone refused as wrong is deleted, so it is not offered again, at that
  zone or any other.
- After the form comes back from a refusal, Enter and a click on Play are ignored for a
  moment, so an Enter still held down, or pressed twice, does not send the same login again.

## When a password is sent

A password is sent when you press **Enter** or click **Play** on the start-up screen, when a
`--server` start with `--password` goes straight in (below), and when you answer yes to
creating a new name. Nothing else sends one. It goes to the zone you picked, and to a server
that zone sends the connection on to.

- **Typed in the box**: what you typed is sent.
- **Saved**: with a name and a zone filled in and the password box empty, the client looks for
  the password saved for that name and puts it in the box, unless you have typed or deleted
  in the box for that name (below). Play pressed before it has been found waits for it, for
  up to eight seconds, rather than sending nothing. If it cannot be read, the form says so and
  waits for you to type it.
- **On the command line**: `--server` with `--password` goes straight in with that password.
  `--server` with no `--password` opens the start-up screen filled in as the command line
  asked, with the password saved for that name in the box if there is one, whichever zone it
  was saved at. It waits for you to press Enter or click Play, as any start does: nothing is
  sent before you do. With none saved, you type the password.

**The saved password goes to any zone you press Play at**, including one you have never
visited and one where you have never used it: that zone receives it. Under older versions,
which kept one for each zone, this could not happen.

The box holds at most **31 characters**, the most a login can carry: one byte for each
character, as the original clients send it. A `--password` longer than that is refused at
the command line rather than cut, and so is an empty `--password ""`. A zone that checks no
password, such as a local test zone, still needs one: give a throwaway such as
`--password x`.

## When a password is saved

Only if you tick **Remember** under the password box, and only once the zone has let the
login in. A mistyped password is never kept. A zone that lets you in without checking the
password (one that keeps no scores, say) saves nothing.

There is one saved password for each name, used for whichever zone you pick, as the original
clients keep one. Names are matched without regard to capitals. It is kept in your operating
system's own password store and nowhere else: never in the settings file, `login.ini` or a
log. A machine with no password store has no Remember line.

Zones on different account servers can know the same name with different passwords. The
saved one is then sent to a zone that may not know it, which that zone counts as a wrong
try. That costs one try: when the zone you picked refuses it as wrong, it is deleted (below),
and it is not sent again until you type it. If the password store will not delete it, the
client says so, never offers it while the delete is owed, and asks the store again at the
next start, before anything is looked up. A wrong password from a server the zone sent the
connection on to is different: see below.

Older versions kept one saved password for each name in each zone. At each start, once the
password store is found, the client makes those one: if every password an older version
kept for a name is the same, that password becomes the name's saved password, and the older
ones are deleted. If they differ, none is used, and the box is empty for that name until you
type the password and get in with Remember ticked; the older ones are deleted at the next
start after that. A name that already has its own saved password keeps it, and its older
ones are deleted.

Leaving Remember unticked deletes nothing. Only unticking it does.

## When a saved password is offered

When the name on the form has a saved password and a zone is picked, it goes in the box,
shown as stars, and Remember is ticked. The first key you type replaces it rather than adding
to it, and Backspace clears it. If you change the name or the zone while it is still there
untouched, it is taken out, and the saved password for the name now on the form is offered
instead: the same one again, if only the zone changed.

Once you have typed or deleted in the box for a name, the box is yours for that name, in
every zone: the saved password is not put back in it, however long it stays empty, and not
when you pick another name or zone and come back. A key that replaces a saved password counts
for the name it was saved for. Another name you have not typed for is still offered its own
saved password.

A saved password comes back for that name in only two cases:

- **A login with that name gets in with Remember ticked, and the password is saved.** What is
  offered then is the password that just got in. A login that gets in with Remember unticked,
  or that a zone lets in without checking the password, saves nothing, so the box stays yours.
- **You start the client again.** As at every start, the saved password is offered, unless a
  delete of it is owed (below).

A saved password longer than 31 characters, kept by an older version, is cut to fit, and the
form says that only its first 31 characters will be sent.

## What each refusal does

**Wrong password.** The box empties and the form says "Wrong password". The saved password
for that name is not offered again on this form, at any zone. If the password refused was the
saved one, the saved one is deleted, for every zone, with any an older version kept for that
name. If it was typed, the saved one is deleted only when it is the same password, and so is
any an older version kept for that name holding it; when the password store cannot tell, the
delete is owed (below). The same happens to a `--password` start that the zone refuses as
wrong: the client ends, and a saved password that is the same one is deleted.

A wrong password from a server the zone sent the connection on to also empties the box, and
the saved password is not offered again on this form. It is not deleted: only the zone you
picked can say its saved password is wrong. So the next time you start the client it is
offered again, at every zone, one Enter from another try: untick Remember if you know it is
wrong.

**Any other refusal** (the zone is full, busy, or does not let this name in), and a login
that times out, is cancelled or loses its connection, says nothing about the password. What
was sent comes back in the box, like a saved password: the first key replaces it, and it
goes if the name or zone changes. The saved password is still offered, unless you have
typed or deleted in the box for that name (above). Each refusal says in its own
words whether trying again can help.

**A name the zone does not know.** The client asks whether to create it, as the original
clients do. Nothing more is sent until you answer.

## When a password is cleared or deleted

- **You untick Remember**: the saved password for that name is deleted at once, with any an
  older version kept for that name in each zone.
- **The zone refuses it as wrong**: as above.
- **You change your password in the game** with `?password=new` (or `?passwd new` or
  `?local_password new` on a zone that keeps its own): the saved password for that name is
  deleted, and the box empties. Next time, type the new password, and tick Remember
  to keep it.

If the password store refuses to save or delete, the client says so: in the game if you are
playing, and on the start-up screen's error line.

A delete is owed from the moment it is asked for until the store has done it: `login.ini`
keeps the name (never the password), and the name's saved password is not offered
meanwhile. So a delete stays owed when:

- the store refuses it, or cannot list or delete the entries an older version kept for the
  name;
- the store never answers before the client ends: it is waiting on an unlock prompt, or the
  client is closed or stopped first, or it has not yet said whether this machine has a
  password store at all;
- there is no password store this run: none on this machine, or one that did not answer in
  time;
- another took its place before it was asked for, while the client was still finding out
  whether there is a password store: a delete for another name, or a check for another name or
  of another password.

A typed password refused as wrong is owed in the same way while the store checks it against
the saved one, and stays owed when the check cannot be made: the store cannot read the saved
password, or the name has no saved password and an older version's entry holding the
refused one will not go, or any of the four cases above. A check that finds the name's
saved password is another one ends it, even when the older entries could not be looked at:
those can never be used over the name's own.

The start-up screen, the first time it shows with a password store, asks the store again for
each delete owed, before anything is looked up; so does a login from it that gets in before
then. A start straight into a zone from the command line does not ask until it comes back to
that screen. Where a check could not be made, that deletes the name's saved password, which
may have been the right one: you type it once more, rather than send a refused one a second
time. The note ends when a delete goes through, or when a password is saved for the name
after a login with it gets in, unless a check of the name is still waiting: then the check's
answer ends it, or it stays owed.

If `login.ini` is there at start but cannot be read (another program has it open without
sharing it, say), which deletes are owed is not known: no saved password is offered that run,
and nothing is deleted for it.

## Bots

`oss-bot` always needs `--password`, never sends an empty one, and refuses one longer than
31 characters. Bots never save a password.

## What recordings keep

A recording made with `--record` blanks the passwords it can recognise. The password in the
login is replaced by a marker, and a chat command that can carry a password keeps its name
with the words after it blanked: your own (`?password`, `?passwd`, `?local_password`), a
squad's (`?squadcreate`, `?squadjoin`, `?squadpassword`) and a staff group's (`?grplogin`).
Anything else you type is kept as typed, so a password sent as ordinary chat by mistake is
in the recording: check one before you share it. Log lines name the entry (the player
name), never the password.

## Encryption

How the login is protected on its way to the zone depends on the encryption the zone
speaks; [encryption.md](encryption.md) has the details. Support for encryption that this
repository does not carry is supplied by a currently private module.
