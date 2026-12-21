// The links and dependency labels also work without scripting.
const graph = document.getElementById('dependencies');
const arrows = graph.querySelector('svg g');
const rows = [...graph.querySelectorAll('.dependency-row')];
const cards = new Map([...graph.querySelectorAll('.dependency-node')].map(card =>
    [card.id, { card, row: rows.indexOf(card.parentElement), incoming: [], outgoing: [] }]));
const edges = [];
const lanes = [];

// Adjacent rows connect directly. Longer edges and cycles alternate between
// the two margins. Reuse a lane only when its vertical spans are disjoint.
function route(from, to) {
    if (to === from + 1) return 0;
    const top = Math.min(from, to);
    const bottom = Math.max(from, to);
    let i = 0;
    while (lanes[i]?.some(span => top <= span.bottom && bottom >= span.top)) i++;
    (lanes[i] ??= []).push({ top, bottom });
    const depth = Math.floor(i / 2) + 1;
    return i % 2 ? depth : -depth;
}

for (const source of cards.values()) {
    for (const id of source.card.dataset.depends.match(/\d+/g) || []) {
        const target = cards.get('issue-' + id);
        const edge = { source, target, lane: route(source.row, target.row) };
        source.outgoing.push(edge);
        target.incoming.push(edge);
        edges.push(edge);
    }
}

// Keep distinct attachment points even for vertically aligned cards.
// Direct edges remain in document order between the two sets of side lanes.
const pitch = 14;
for (const { card, incoming, outgoing } of cards.values()) {
    const count = Math.max(incoming.length, outgoing.length);
    if (count > 6) card.style.minWidth = (count + 2) * pitch + 'px';
    for (const group of [incoming, outgoing]) {
        group.sort((a, b) => a.lane - b.lane);
    }
}
const depth = Math.ceil(lanes.length / 2);
if (depth > 1) graph.style.paddingInline = depth * pitch + 'px';

// Reserve a horizontal track for each side route across the entire row.
// Turn the outermost lanes closest to the cards so the turns nest. Direct
// edges run straight through the tracks before curving in the grid gap.
function spaceTurns(group, key) {
    group.sort((a, b) => Math.abs(b.lane) - Math.abs(a.lane));
    let distance = 0;
    for (const edge of group) {
        if (edge.lane) distance += pitch;
        edge[key] = distance;
    }
    return distance + 'px';
}

rows.forEach((row, index) => {
    row.style.marginTop = spaceTurns(edges.filter(e => e.target.row === index), 'entry');
    row.style.marginBottom = spaceTurns(edges.filter(e => e.source.row === index), 'exit');
});

function anchor(box, group, edge) {
    return box.left + box.width * (group.indexOf(edge) + 1) / (group.length + 1);
}

// Measure again after wrapping, resizing or font changes.
function drawDependencies() {
    const bounds = graph.getBoundingClientRect();
    const boxes = [...cards.values()].map(node => node.card.getBoundingClientRect());
    const left = Math.min(...boxes.map(box => box.left)) - bounds.left;
    const right = Math.max(...boxes.map(box => box.right)) - bounds.left;
    const paths = edges.map(edge => {
        const { source, target, lane } = edge;
        const from = source.card.getBoundingClientRect();
        const to = target.card.getBoundingClientRect();
        const x = anchor(from, source.outgoing, edge) - bounds.left;
        const y = from.bottom - bounds.top;
        const endX = anchor(to, target.incoming, edge) - bounds.left;
        const endY = to.top - bounds.top;
        const exitY = y + edge.exit;
        const entryY = endY - edge.entry;
        const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
        let d = `M${x} ${y}`;
        if (edge.exit) d += ` V${exitY}`;
        if (lane === 0) {
            const mid = (exitY + entryY) / 2;
            d += ` C${x} ${mid} ${endX} ${mid} ${endX} ${entryY}`;
        } else {
            const offset = (Math.abs(lane) - .5) * pitch;
            const side = lane < 0 ? left - offset : right + offset;
            d += ` H${side} V${entryY} H${endX}`;
        }
        // A zero-length final segment can turn the SVG marker sideways.
        if (edge.entry) d += ` V${endY}`;
        path.setAttribute('d', d);
        return path;
    });
    arrows.replaceChildren(...paths);
}

const resize = new ResizeObserver(drawDependencies);
resize.observe(graph);
for (const { card } of cards.values()) resize.observe(card);
