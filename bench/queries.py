"""The benchmark workload: one list of queries, written once in Cypher, with the small
per-engine differences (shortest-path syntax) kept next to each query."""
import random

def workload(n_persons=100_000, seed=11):
    r = random.Random(seed)
    ids = lambda k: [{"id": r.randrange(n_persons)} for _ in range(k)]
    pairs = lambda k: [{"a": r.randrange(n_persons), "b": r.randrange(2000)} for _ in range(k)]
    q = []
    def add(name, query, params=None, repeat=5, **dialects):
        q.append({"name": name, "query": query, "params": params or [{}], "repeat": repeat, "dialects": dialects})
    add("q1 top-3 most followed",
        "MATCH (f:Person)-[:FOLLOWS]->(p:Person) RETURN p.id AS id, count(f) AS n ORDER BY n DESC, id LIMIT 3")
    add("q2 city of the most followed",
        "MATCH (f:Person)-[:FOLLOWS]->(p:Person) WITH p, count(f) AS n ORDER BY n DESC LIMIT 1 MATCH (p)-[:LIVES_IN]->(c:City) RETURN p.id, n, c.name")
    add("q3 youngest cities of a country",
        "MATCH (p:Person)-[:LIVES_IN]->(c:City) WHERE c.country = $country RETURN c.name AS city, avg(p.age) AS a ORDER BY a, city LIMIT 5",
        [{"country": "Country00"}])
    add("q4 people aged 30-40 by country",
        "MATCH (p:Person)-[:LIVES_IN]->(c:City) WHERE p.age >= 30 AND p.age <= 40 RETURN c.country AS country, count(*) AS n ORDER BY n DESC, country LIMIT 3")
    add("q5 women with an interest in a city",
        "MATCH (p:Person)-[:HAS_INTEREST]->(i:Interest), (p)-[:LIVES_IN]->(c:City) WHERE i.name = $interest AND p.gender = 'f' AND c.name = $city RETURN count(p) AS n",
        [{"interest": "interest07", "city": "City0000"}])
    add("q6 cities with most women with an interest",
        "MATCH (p:Person)-[:HAS_INTEREST]->(i:Interest), (p)-[:LIVES_IN]->(c:City) WHERE i.name = $interest AND p.gender = 'f' RETURN c.name AS city, count(p) AS n ORDER BY n DESC, city LIMIT 5",
        [{"interest": "interest07"}])
    add("q7 count all 2-hop follow paths",
        "MATCH (a:Person)-[:FOLLOWS]->(b:Person)-[:FOLLOWS]->(c:Person) RETURN count(*) AS n")
    add("q8 count filtered 2-hop follow paths",
        "MATCH (a:Person)-[:FOLLOWS]->(b:Person)-[:FOLLOWS]->(c:Person) WHERE b.age < 50 AND c.age > 25 RETURN count(*) AS n")
    add("q9 point lookup by key (x1000)",
        "MATCH (p:Person {id: $id}) RETURN p.name, p.age", ids(1000), repeat=1)
    add("q10 who a person follows (x1000)",
        "MATCH (p:Person {id: $id})-[:FOLLOWS]->(f:Person) RETURN f.id", ids(1000), repeat=1)
    add("q11 followers of a person (x200)",
        "MATCH (p:Person {id: $id})<-[:FOLLOWS]-(f:Person) RETURN count(f) AS n", [{"id": i} for i in range(0, 2000, 10)], repeat=1)
    add("q12 distinct friends of friends (x200)",
        "MATCH (p:Person {id: $id})-[:FOLLOWS]->(:Person)-[:FOLLOWS]->(f:Person) RETURN count(DISTINCT f) AS n", ids(200), repeat=1)
    add("q13 count 3-hop paths from a person (x50)",
        "MATCH (p:Person {id: $id})-[:FOLLOWS]->(:Person)-[:FOLLOWS]->(:Person)-[:FOLLOWS]->(f:Person) RETURN count(*) AS n", ids(50), repeat=1)
    add("q14 shortest follow path (x100)",
        "MATCH (a:Person {id: $a}), (b:Person {id: $b}) MATCH p = shortestPath((a)-[:FOLLOWS*..6]->(b)) RETURN length(p) AS hops",
        pairs(100), repeat=1,
        kuzu="MATCH p = (a:Person {id: $a})-[:FOLLOWS* SHORTEST 1..6]->(b:Person {id: $b}) RETURN length(p) AS hops",
        falkordb="MATCH (a:Person {id: $a}), (b:Person {id: $b}) WITH shortestPath((a)-[:FOLLOWS*..6]->(b)) AS p WHERE p IS NOT NULL RETURN length(p) AS hops")
    return q

if __name__ == "__main__":
    import json, sys
    json.dump(workload(), open(sys.argv[1], "w"))
