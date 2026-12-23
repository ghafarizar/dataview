//! Query plans and traces, in one form for every server.

use serde_json::{Map, Value};

#[derive(Clone, Debug)]
pub enum Explained {
    /// With what the server printed. Not every kind of EXPLAIN is a tree of steps.
    Plan(Option<Plan>, String),
    Trace(Trace),
}

/// A plan as a tree. Every step comes after its parent.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub steps: Vec<Step>,
    pub summary: Vec<(String, String)>,
}

impl Plan {
    /// The statement was run to get this.
    pub fn ran(&self) -> bool {
        self.steps.iter().any(|step| step.skipped || step.rows.is_some() || step.time.is_some())
    }
}

#[derive(Clone, Debug, Default)]
pub struct Step {
    pub parent: Option<usize>,
    pub name: String,
    /// The table, condition or order it works with.
    pub about: String,
    /// Index use, where the server does not estimate rows.
    pub note: String,
    /// Milliseconds spent here, without the steps below. Only known if the statement ran.
    pub time: Option<f64>,
    /// Estimated cost, without the steps below.
    pub cost: Option<f64>,
    /// Share of the whole time, or else of the whole cost. 0 to 1.
    pub share: Option<f64>,
    pub rows: Option<f64>,
    pub planned: Option<f64>,
    /// Rows found for each row that was planned.
    pub off: Option<f64>,
    /// The statement ran, but never needed this step.
    pub skipped: bool,
    pub details: Vec<(String, String)>,
}

/// What each node did while a statement ran.
#[derive(Clone, Debug, Default)]
pub struct Trace {
    pub events: Vec<Event>,
    pub summary: Vec<(String, String)>,
    /// Microseconds, at least up to the last event.
    pub total: f64,
}

#[derive(Clone, Debug)]
pub struct Event {
    pub node: String,
    pub thread: String,
    pub activity: String,
    /// Microseconds since the node started on the statement.
    pub at: f64,
    /// When the event before it happened on the same thread.
    pub since: f64,
}

/// Reads a plan in JSON, or in the usual text of PostgreSQL.
// shortcut: serde_json stops at 128 levels, about 60 steps below each other, raise it if one is deeper.
pub fn read(text: &str) -> Option<Plan> {
    let json = text.trim_start().starts_with('[');
    let value = if json { serde_json::from_str(text).ok()? } else { postgres(text)? };
    // shortcut: only the first plan is drawn, a statement has more only if a RULE rewrites it.
    let top = value.get(0)?.as_object()?;
    let root = top.get("Plan")?.as_object()?;
    let (mut steps, mut nodes) = (vec![], vec![]);
    walk(root, None, 0., &mut steps, &mut nodes);
    for ix in 0..nodes.len() {
        // Under a LIMIT a step is priced as if it ran to its end, which can be above the whole.
        if let Some(most) = steps[ix].parent.and_then(|parent| nodes[parent].cost) {
            nodes[ix].cost = nodes[ix].cost.map(|cost| cost.min(most));
        }
    }
    let number = |name| top.get(name).and_then(Value::as_f64);
    own_share(&mut steps, &nodes, number("Execution Time"));
    let summary = top.iter().filter(|(name, _)| *name != "Plan").filter_map(detail).collect();
    Some(Plan { steps, summary })
}

/// Turns the text into what PostgreSQL gives for the same plan as JSON.
fn postgres(text: &str) -> Option<Value> {
    const AFTER: [&str; 7] =
        ["Planning", "Execution Time", "Trigger ", "JIT", "Settings", "Query Identifier", "Serialization"];
    // YAML, XML and the two sentences that stand for no plan.
    if ["- ", "<", "Utility ", "Query "].iter().any(|start| text.starts_with(start)) {
        return None;
    }
    // The steps from the root down to the last one, with where they start in the line.
    let mut open: Vec<(usize, Map<String, Value>)> = vec![];
    let mut top = Map::new();
    let (mut label, mut last, mut ended) = (None, String::new(), false);
    let mut lines = text.lines().filter(|line| !line.trim().is_empty()).peekable();
    while let Some(line) = lines.next() {
        let flat = line.trim_start();
        let at = line.len() - flat.len();
        let step = flat.strip_prefix("->  ");
        if step.is_some() || open.is_empty() {
            // A step with a label is drawn further in than the steps beside it.
            let (at, label) = label.take().map_or((at, None), |(at, label): (_, &str)| (at, Some(label)));
            while open.len() > 1 && open.last().is_some_and(|(above, _)| *above >= at) {
                close(&mut open);
            }
            // The tree is walked by recursion.
            if open.len() > 500 {
                return None;
            }
            let mut json = postgres_step(step.unwrap_or(flat));
            if let Some(label) = label {
                let sort = if label.starts_with("SubPlan") { "SubPlan" } else { "InitPlan" };
                json.insert("Parent Relationship".into(), sort.into());
                json.insert("Subplan Name".into(), label.into());
            }
            open.push((at, json));
            last.clear();
            continue;
        }
        let below = lines.peek().is_some_and(|next| next.trim_start().starts_with("->  "));
        if below && ["CTE ", "InitPlan ", "SubPlan "].iter().any(|start| flat.starts_with(start)) {
            label = Some((at, flat));
            continue;
        }
        let after = at == 0 && AFTER.iter().any(|start| flat.starts_with(start));
        ended |= after;
        let into = if ended { &mut top } else { &mut open.last_mut()?.1 };
        let pair = flat.split_once(": ").or_else(|| Some((flat.strip_suffix(':')?, "")));
        match pair.filter(|_| after || !ended) {
            Some((name, value)) => {
                add(into, name, value.trim_start());
                last = name.to_string();
            }
            // Text in quotes can have line breaks.
            None => add(into, &last, flat),
        }
    }
    while open.len() > 1 {
        close(&mut open);
    }
    top.insert("Plan".into(), Value::Object(open.pop()?.1));
    Some(Value::Array(vec![Value::Object(top)]))
}

/// Puts the last step into the one above it.
fn close(open: &mut Vec<(usize, Map<String, Value>)>) {
    let Some((_, step)) = open.pop() else { return };
    if let Some((_, above)) = open.last_mut()
        && let Value::Array(steps) = above.entry("Plans").or_insert_with(|| Value::Array(vec![]))
    {
        steps.push(Value::Object(step));
    }
}

fn add(json: &mut Map<String, Value>, name: &str, value: &str) {
    let value = match json.get(name).map(show) {
        Some(old) if !old.is_empty() => Value::String(format!("{old}\n{value}")),
        _ if name.ends_with("Time") => figure(value.trim_end_matches(" ms")),
        _ => value.parse::<i64>().map_or_else(|_| value.into(), Value::from),
    };
    json.insert(name.to_string(), value);
}

fn figure(text: &str) -> Value {
    let whole = text.parse::<i64>().map(Value::from);
    whole.or_else(|_| text.parse::<f64>().map(Value::from)).unwrap_or_else(|_| text.into())
}

/// Reads `Index Scan using a on b c  (cost=0.28..8.31 rows=2 width=10) (actual time=…)`.
fn postgres_step(line: &str) -> Map<String, Value> {
    let ends = ["  (cost=", " (actual ", " (never executed)"];
    let end = ends.iter().filter_map(|end| line.find(end)).min().unwrap_or(line.len());
    let (what, figures) = (line[..end].trim_end(), &line[end..]);
    let mut json = Map::new();
    let mut set = |name: &str, value: Value| json.insert(name.to_string(), value);
    let places = [what.find(" using "), what.find(" on ")];
    let at = places.into_iter().flatten().min().unwrap_or(what.len());
    let (ty, mut rest) = what.split_at(at);
    set("Node Type", ty.into());
    if let Some(index) = rest.strip_prefix(" using ") {
        let (index, table) = identifier(index);
        set("Index Name", index.into());
        rest = table;
    }
    if let Some(target) = rest.strip_prefix(" on ") {
        let (name, alias) = identifier(target);
        match ty {
            _ if ty.ends_with("Bitmap Index Scan") => set("Index Name", name.into()),
            _ if ty.ends_with("Function Scan") => set("Function Name", name.into()),
            // Without quotes, as in the label above the CTE itself.
            _ if ty.ends_with("CTE Scan") => {
                set("CTE Name", name.trim_matches('"').replace("\"\"", "\"").into())
            }
            _ => set("Relation Name", name.into()),
        };
        if !alias.trim().is_empty() {
            set("Alias", alias.trim().into());
        }
    }
    let mut actual = false;
    for word in figures.split([' ', '(', ')']) {
        let sort = if actual { "Actual" } else { "Plan" };
        match word.split_once('=') {
            Some((name @ ("cost" | "time"), value)) => {
                let (first, all) = value.split_once("..").unwrap_or(("", value));
                let name = if name == "cost" { "Cost" } else { "Time" };
                let actual = if actual { "Actual " } else { "" };
                set(&format!("{actual}Startup {name}"), figure(first));
                set(&format!("{actual}Total {name}"), figure(all));
            }
            Some(("rows", value)) => drop(set(&format!("{sort} Rows"), figure(value))),
            Some(("width", value)) => drop(set("Plan Width", figure(value))),
            Some(("loops", value)) => drop(set("Actual Loops", figure(value))),
            None if word == "actual" => actual = true,
            None if word == "never" => drop(set("Actual Loops", 0.into())),
            _ => {}
        }
    }
    json
}

/// Splits after a name, which can be in quotes and have a schema.
fn identifier(text: &str) -> (&str, &str) {
    let mut quoted = false;
    let end = text.find(|c| {
        quoted ^= c == '"';
        c == ' ' && !quoted
    });
    text.split_at(end.unwrap_or(text.len()))
}

/// Reads what EXPLAIN ANALYZE of ClickHouse prints, which it cannot do as JSON.
pub fn clickhouse(text: &str) -> Option<Plan> {
    let (head, mut rest) = text.trim().strip_prefix("Query summary:")?.split_once("\n\n")?;
    if rest.starts_with("Output:") {
        rest = rest.split_once("\n\n")?.1;
    }
    let pair = |line: &str| match line.split_once(':') {
        Some((name, value)) => (name.to_string(), value.trim().to_string()),
        None => {
            let (name, value) = line.split_once(' ').unwrap_or((line, ""));
            (name.to_string(), value.to_string())
        }
    };
    let mut plan = Plan { summary: head.trim().lines().map(|line| pair(line.trim())).collect(), ..Default::default() };
    // The steps from the root down to the last one, with where they start in the line.
    let mut open: Vec<(usize, usize)> = vec![];
    let mut margin = None;
    for line in rest.lines() {
        let drawn = |c: &char| matches!(c, '│' | ' ');
        let at = line.chars().take_while(drawn).count();
        let flat: &str = line.trim_start_matches(['│', ' ']);
        let step = flat.strip_prefix("├──").or_else(|| flat.strip_prefix("└──"));
        if step.is_some() || open.is_empty() {
            let at = if step.is_some() { at + 1 } else { 0 };
            open.retain(|(above, _)| *above < at);
            let (name, about) = step.unwrap_or(flat).split_once(" (").unwrap_or((step.unwrap_or(flat), ""));
            plan.steps.push(Step {
                parent: open.last().map(|(_, ix)| *ix),
                name: name.to_string(),
                about: about.strip_suffix(')').unwrap_or(about).to_string(),
                ..Default::default()
            });
            open.push((at, plan.steps.len() - 1));
            margin = None;
            continue;
        }
        let step = plan.steps.last_mut()?;
        if at > *margin.get_or_insert(at) && let Some((_, value)) = step.details.last_mut() {
            *value = format!("{value}\n{flat}").trim_start().to_string();
            continue;
        }
        let (name, value) = pair(flat);
        match &*name {
            // step 2.58 us (0.39%) · branch 153.79 us (22.99%)
            "Time" => {
                let own = value.strip_prefix("step ").and_then(|own| own.split(')').next());
                let (time, share) = own.and_then(|own| own.split_once(" (")).unwrap_or_default();
                step.time = amount(time);
                step.share = share.trim_end_matches('%').parse::<f64>().ok().map(|share| share / 100.);
            }
            // rows 4.44 billion → 3 (0.00%) · 39.99 GB → 97 B
            "I/O" => {
                let out = value.split(" · ").next().and_then(|rows| rows.split_once(" → "));
                step.rows = out.and_then(|(_, out)| amount(out.split(" (").next()?));
            }
            _ => {}
        }
        step.details.push((name, value));
    }
    (!plan.steps.is_empty()).then_some(plan)
}

/// A count, or a time in milliseconds.
fn amount(text: &str) -> Option<f64> {
    let (number, unit) = text.trim().split_once(' ').unwrap_or((text.trim(), ""));
    let times = match unit {
        "" | "ms" => 1.,
        "ns" => 1e-6,
        "us" => 1e-3,
        "s" | "thousand" => 1e3,
        "million" => 1e6,
        "billion" => 1e9,
        "trillion" => 1e12,
        "quadrillion" => 1e15,
        _ => return None,
    };
    Some(number.parse::<f64>().ok()? * times)
}

/// Numbers of a step that still include the steps below it.
struct Node<'a> {
    json: &'a Map<String, Value>,
    time: Option<f64>,
    cost: Option<f64>,
}

fn walk<'a>(
    json: &'a Map<String, Value>,
    parent: Option<usize>,
    workers: f64,
    steps: &mut Vec<Step>,
    nodes: &mut Vec<Node<'a>>,
) {
    let number = |name| json.get(name).and_then(Value::as_f64);
    let loops = number("Actual Loops");
    // Times and rows are averages per loop. Workers loop at the same time, not one after another.
    let turns = loops.map(|loops| loops / (workers + 1.).min(loops).max(1.));
    let time = number("Actual Total Time").zip(turns).map(|(time, turns)| time * turns);
    let (rows, planned) = (number("Actual Rows"), number("Plan Rows"));
    let skipped = loops == Some(0.);
    let all = |rows: Option<f64>| rows.map(|rows| rows * loops.unwrap_or(1.).max(1.));
    let ix = steps.len();
    steps.push(Step {
        parent,
        name: name(json),
        about: about(json),
        note: index_use(json),
        rows: all(rows).filter(|_| !skipped),
        planned: all(planned),
        // Servers never plan less than one row, so less than one found is no mistake.
        off: rows.zip(planned).filter(|_| !skipped).map(|(rows, plan)| rows.max(1.) / plan.max(1.)),
        skipped,
        details: json.iter().filter(|(name, _)| *name != "Plans").filter_map(detail).collect(),
        ..Default::default()
    });
    nodes.push(Node { json, time, cost: number("Total Cost") });
    let workers = number("Workers Launched").unwrap_or(workers);
    for child in json.get("Plans").and_then(Value::as_array).into_iter().flatten() {
        if let Some(child) = child.as_object() {
            walk(child, Some(ix), workers, steps, nodes);
        }
    }
}

/// Takes the steps below out of the time and cost of each step.
fn own_share(steps: &mut [Step], nodes: &[Node], total: Option<f64>) {
    let text = |ix: usize, name| nodes[ix].json.get(name).and_then(Value::as_str);
    for (step, node) in steps.iter_mut().zip(nodes) {
        (step.time, step.cost) = (node.time, node.cost);
    }
    let mut first = vec![];
    for (ix, node) in nodes.iter().enumerate() {
        let Some(parent) = steps[ix].parent else { continue };
        if let (Some(cost), Some(below)) = (&mut steps[parent].cost, node.cost) {
            *cost = (*cost - below).max(0.);
        }
        if text(ix, "Parent Relationship") == Some("InitPlan") {
            first.push(ix);
        } else if let (Some(time), Some(below)) = (&mut steps[parent].time, node.time) {
            *time = (*time - below).max(0.);
        }
    }
    for ix in first {
        // The time of a CTE counts in the step that reads it, not in the one it is listed under.
        let cte = text(ix, "Subplan Name").and_then(|name| name.strip_prefix("CTE "));
        let reader = (0..nodes.len())
            .filter(|at| cte.is_some() && text(*at, "CTE Name") == cte)
            .max_by(|a, b| nodes[*a].time.partial_cmp(&nodes[*b].time).unwrap_or(std::cmp::Ordering::Equal));
        let payer = reader.or(steps[ix].parent);
        // If it does not fit, a deeper step ran it, and the plan does not say which.
        if let Some(payer) = payer
            && let (Some(time), Some(below)) = (&mut steps[payer].time, nodes[ix].time)
            && *time >= below
        {
            *time -= below;
        }
    }
    let timed = nodes[0].time.is_some();
    let total = if timed { total.or(nodes[0].time) } else { nodes[0].cost };
    for step in steps {
        let own = if timed { step.time } else { step.cost };
        step.share = own.zip(total).map(|(own, total)| (own / total.max(f64::EPSILON)).min(1.));
    }
}

fn name(json: &Map<String, Value>) -> String {
    let text = |name| json.get(name).and_then(Value::as_str).unwrap_or_default();
    let ty = text("Node Type");
    let mut name = match (ty, text("Strategy")) {
        ("Aggregate", "Hashed") => "Hash Aggregate".to_string(),
        ("Aggregate", "Sorted") => "Group Aggregate".to_string(),
        ("ModifyTable", _) => text("Operation").to_string(),
        _ => ty.to_string(),
    };
    if !matches!(text("Join Type"), "" | "Inner") {
        name += &format!(" ({})", text("Join Type"));
    }
    if matches!(text("Partial Mode"), "Partial" | "Finalize") {
        name = format!("{} {name}", text("Partial Mode"));
    }
    if json.get("Parallel Aware") == Some(&Value::Bool(true)) {
        name = format!("Parallel {name}");
    }
    name
}

fn about(json: &Map<String, Value>) -> String {
    let get = |name| json.get(name).map(show).unwrap_or_default();
    let mut parts = vec![get("Subplan Name")];
    let table = get("Relation Name");
    if !table.is_empty() {
        let schema = get("Schema");
        parts.push(if schema.is_empty() { table } else { format!("{schema}.{table}") });
    }
    let more = [
        "Index Name", "Function Name", "CTE Name", "Hash Cond", "Merge Cond", "Join Filter", "Sort Key",
        "Group Key", "Description",
    ];
    parts.extend(more.map(get));
    parts.retain(|part| !part.is_empty());
    parts.join(" · ")
}

/// How much of a ClickHouse table is left after its last index.
fn index_use(json: &Map<String, Value>) -> String {
    let last = json.get("Indexes").and_then(Value::as_array).and_then(|all| all.last());
    let part = |name: &str| {
        let get = |which| last?.get(format!("{which} {name}"))?.as_u64();
        Some(format!("{} of {} {}", get("Selected")?, get("Initial")?, name.to_lowercase()))
    };
    [part("Parts"), part("Granules")].into_iter().flatten().collect::<Vec<_>>().join(", ")
}

/// Leaves out what says nothing: switches that are off and blocks that were not touched.
fn detail((name, value): (&String, &Value)) -> Option<(String, String)> {
    let empty = value == &Value::Bool(false)
        || name.ends_with("Blocks") && value.as_f64() == Some(0.)
        || value.as_array().is_some_and(Vec::is_empty);
    let unit = if name.ends_with("Time") && value.is_number() { " ms" } else { "" };
    let shown = show(value);
    (!empty && !shown.is_empty()).then(|| (name.clone(), shown + unit))
}

fn show(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => {
            let between = if items.iter().any(Value::is_object) { "\n" } else { ", " };
            items.iter().map(show).collect::<Vec<_>>().join(between)
        }
        Value::Object(fields) => {
            let fields = fields.iter().filter_map(detail);
            fields.map(|(name, value)| format!("{name}: {value}")).collect::<Vec<_>>().join(", ")
        }
        other => other.to_string(),
    }
}
