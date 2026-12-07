"""Generates a deterministic social network as CSV files (no dependencies).

Shape follows the public "kuzudb-study" benchmark: persons who follow each other with a
heavy-tailed popularity, live in cities and have interests.

    python3 bench/gen_social.py OUT_DIR [persons=100000] [follows_per_person=24]
"""
import os, random, sys

out = sys.argv[1]
n = int(sys.argv[2]) if len(sys.argv) > 2 else 100_000
avg = int(sys.argv[3]) if len(sys.argv) > 3 else 24
rnd = random.Random(7)
os.makedirs(out, exist_ok=True)

countries = [f"Country{i:02d}" for i in range(40)]
cities = [(i, f"City{i:04d}", countries[min(int(rnd.paretovariate(1.2)) - 1, 39)]) for i in range(2000)]
interests = [(i, f"interest{i:02d}") for i in range(40)]
first = ["Ana", "Beto", "Caro", "Dani", "Eva", "Fabi", "Gus", "Hugo", "Ines", "Juan", "Kari", "Luis", "Mara", "Nico", "Olga", "Paco"]

with open(f"{out}/city.csv", "w") as f:
    f.write("id,name,country\n")
    for c in cities:
        f.write(f"{c[0]},{c[1]},{c[2]}\n")
with open(f"{out}/interest.csv", "w") as f:
    f.write("id,name\n")
    for i in interests:
        f.write(f"{i[0]},{i[1]}\n")
with open(f"{out}/person.csv", "w") as f, open(f"{out}/lives_in.csv", "w") as l, open(f"{out}/has_interest.csv", "w") as h:
    f.write("id,name,age,gender\n")
    l.write("from,to\n")
    h.write("from,to\n")
    for i in range(n):
        f.write(f"{i},{rnd.choice(first)}{i},{rnd.randint(16, 80)},{rnd.choice('fm')}\n")
        l.write(f"{i},{min(int(rnd.paretovariate(0.9)) - 1, 1999)}\n")
        for k in rnd.sample(range(40), rnd.randint(1, 5)):
            h.write(f"{i},{k}\n")
with open(f"{out}/follows.csv", "w") as f:
    f.write("from,to\n")
    m = 0
    for i in range(n):
        seen = set()
        for _ in range(max(1, int(rnd.expovariate(1 / avg)))):
            # Popular accounts have low ids: a heavy tail of followers.
            j = min(int(n * (rnd.random() ** 2.5)), n - 1)
            if j != i and j not in seen:
                seen.add(j)
                f.write(f"{i},{j}\n")
                m += 1
print(f"{n} persons, {m} follows → {out}")
