TRACKS = {f"t{i:02d}.mp3" for i in range(1, 21)}


def playlist_problem(pl):
    """None if the persisted playlist respects "every track once per round", else a description."""
    q, h, c = pl.get("queue", []), pl.get("history", []), pl.get("current")
    cur = [c] if c else []
    if not set(q + h + cur) <= TRACKS:
        return "unknown tracks"
    if len(set(q)) != len(q) or (c and c in q):
        return "duplicates in queue/current"
    played = len(TRACKS) - len(q) - len(cur)
    round_ = (h[-played:] if played > 0 else []) + cur + q
    if sorted(round_) != sorted(TRACKS):
        return f"round broken: queue {len(q)}, current {c}, round history {h[-played:] if played > 0 else []}"
    return None
