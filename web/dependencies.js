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
        const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
        if (lane === 0) {
            const mid = (y + endY) / 2;
            path.setAttribute('d', `M${x} ${y} C${x} ${mid} ${endX} ${mid} ${endX} ${endY}`);
        } else {
            const offset = (Math.abs(lane) - .5) * pitch;
            const side = lane < 0 ? left - offset : right + offset;
            const turn = 12 + 9 * Math.abs(lane) / depth;
            path.setAttribute('d', `M${x} ${y} v${turn} H${side} V${endY - turn} H${endX} V${endY}`);
        }
        return path;
    });
    arrows.replaceChildren(...paths);
}

const resize = new ResizeObserver(drawDependencies);
resize.observe(graph);
for (const { card } of cards.values()) resize.observe(card);
