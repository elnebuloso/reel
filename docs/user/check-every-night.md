# How to have reel check every night

This is how you set up `reel run` as a systemd timer that checks a collection every night, heals it and
adds chapters, in portions of at most two hours. For machines without systemd there is a cron entry at
the end.

The examples use the collection `/srv/films` and the user `media`, who owns the films. Put in your own.

## What you need

- reel is installed, see [How to install or update reel](install-reel.md).
- The user reel runs as may write in every folder of the collection: reel puts a sidecar
  (`film.mp4.reel`) beside each film, writes chapters into the films and puts copies of healed films into
  `.repair/`.

## 1. Set up the collection for reel

In a collection without `.reel/`, a run without a terminal writes nothing and ends with exit code `2`,
because nobody is there to confirm the first run. So create the folder yourself, with a configuration that
limits every run:

```bash
sudo -u media mkdir /srv/films/.reel
sudo -u media tee /srv/films/.reel/config.toml >/dev/null <<'END'
budget = "2h"
END
```

Without `budget` the first run checks every film up to the level `full`, which takes days for a large
collection. With `budget = "2h"` a run starts no further film after two hours, and the next one goes on
from there.

reel writes chapters directly into the films; `reel undo FILE` takes them back. If you would rather have
copies in `.chapters/` that you accept with `reel review`, add `chapters = "copy"`. All keys are listed
under [Configuration](configuration.md).

**If the collection does not only hold MP4 files**, reel sees the others only if you name their
extensions. Add the whole list to `config.toml`, `mp4` included; it then applies to every command in this
collection:

```toml
ext = ["mp4", "mkv", "ts"]
```

Check what a run would do, without writing anything:

```bash
sudo -u media reel run --dry-run /srv/films
```

The first line names every setting and where it comes from; it should say `budget=2h (config)`.

## 2. Create the service and the timer

Create `/etc/systemd/system/reel.service`:

```ini
[Unit]
Description=reel: check the video collection
RequiresMountsFor=/srv/films

[Service]
Type=oneshot
User=media
ExecStart=/usr/local/bin/reel run /srv/films
SuccessExitStatus=1
```

`SuccessExitStatus=1` keeps the service green when reel has found something for you. Exit code `1` means
"have a look": a new finding, or a copy waiting for `reel review`. Only `2`, a failed run, then counts as
an error. If you want a message through `OnFailure=` for every finding, leave the line out.

Create `/etc/systemd/system/reel.timer`:

```ini
[Unit]
Description=reel every night

[Timer]
OnCalendar=*-*-* 02:00
Persistent=true

[Install]
WantedBy=timers.target
```

`Persistent=true` makes up for a run that was missed because the machine was off.

Load the units and switch the timer on:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now reel.timer
```

`systemctl list-timers reel.timer` shows the next run if it worked. To undo this, run
`sudo systemctl disable --now reel.timer` and delete the two files.

## 3. Watch the first run

You do not have to wait until night:

```bash
sudo systemctl start reel.service
journalctl -u reel.service -e
```

`start` returns only when the run ends, after about two hours. If a film is still being read when the
budget ends, reel gives it up and checks it in the next run; only the first film of a run is always
checked to the end.

There are never two runs at once: a second one meets the lock in `.reel/lock` and ends right away.
`sudo systemctl stop reel.service` ends a run within seconds; the film it was working on is checked again
next time.

reel runs at low priority for processor and disk and lets other programs go first. The service needs no
`Nice=` of its own.

## 4. After the runs

- `reel status /srv/films` shows how the collection stands without reading a film: healthy, not fully
  checked, damaged, due, waiting, and the next step.
- `reel show /srv/films/<film>` shows everything about a film with a finding.
- `reel review /srv/films` presents the waiting copies: healed ones from `.repair/` and, with
  `chapters = "copy"`, those with chapters from `.chapters/`.

Every run also stores its report as JSON in `/srv/films/.reel/reports/`.

## Without systemd: cron

In the crontab of `media` (`sudo crontab -u media -e`):

```text
0 2 * * * /usr/local/bin/reel run /srv/films
```

cron ignores the exit code and sends the output by mail where that is set up. Step 1 applies here too:
without `.reel/` this run writes nothing either. If a run is still going at the next start time, the new
one ends at the lock.

What the levels of a run check and when a film is due again:
[About the check levels](check-levels.md).
