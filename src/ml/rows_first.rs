use anyhow::{Context, Result, bail};

const MODEL_GRAPH: u64 = 7;
const GRAPH_NODE: u64 = 1;
const GRAPH_INITIALIZER: u64 = 5;
const GRAPH_OUTPUT: u64 = 12;
const NODE_INPUT: u64 = 1;
const NODE_OUTPUT: u64 = 2;
const NODE_NAME: u64 = 3;
const NODE_OP_TYPE: u64 = 4;
const NODE_ATTRIBUTE: u64 = 5;
const TENSOR_DIMS: u64 = 1;
const TENSOR_NAME: u64 = 8;
const VALUE_INFO_NAME: u64 = 1;
const ATTRIBUTE_NAME: u64 = 1;
const ATTRIBUTE_INT: u64 = 3;

const LEN: u64 = 2;

struct Field<'a> {
    number: u64,
    wire: u64,
    /// The tag, the length if any, and the payload
    whole: &'a [u8],
    payload: &'a [u8],
}

fn varint(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *buf.get(*pos).context("truncated varint")?;
        *pos += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    bail!("varint longer than 10 bytes")
}

fn fields(buf: &[u8]) -> Result<Vec<Field<'_>>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < buf.len() {
        let start = pos;
        let tag = varint(buf, &mut pos)?;
        let (wire, number) = (tag & 7, tag >> 3);
        let (from, to) = match wire {
            0 => {
                let from = pos;
                varint(buf, &mut pos)?;
                (from, pos)
            }
            1 => (pos, pos + 8),
            5 => (pos, pos + 4),
            LEN => {
                let len = usize::try_from(varint(buf, &mut pos)?).context("field too long")?;
                (pos, pos.checked_add(len).context("field too long")?)
            }
            _ => bail!("protobuf wire type {wire} is not supported"),
        };
        let payload = buf.get(from..to).context("truncated protobuf field")?;
        pos = to;
        out.push(Field {
            number,
            wire,
            whole: &buf[start..to],
            payload,
        });
    }
    Ok(out)
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(u8::try_from(value & 0x7f).unwrap_or(0) | 0x80);
        value >>= 7;
    }
    out.push(u8::try_from(value).unwrap_or(0));
}

fn put_bytes(out: &mut Vec<u8>, number: u64, payload: &[u8]) {
    put_varint(out, number << 3 | LEN);
    put_varint(out, u64::try_from(payload.len()).unwrap_or(u64::MAX));
    out.extend_from_slice(payload);
}

fn text(payload: &[u8]) -> String {
    String::from_utf8_lossy(payload).into_owned()
}

struct Node<'a> {
    fields: Vec<Field<'a>>,
    inputs: Vec<String>,
    outputs: Vec<String>,
    name: String,
    op_type: String,
}

impl<'a> Node<'a> {
    fn parse(buf: &'a [u8]) -> Result<Self> {
        let fields = fields(buf)?;
        let strings = |number| -> Vec<String> {
            fields
                .iter()
                .filter(|field| field.number == number && field.wire == LEN)
                .map(|field| text(field.payload))
                .collect()
        };
        let one = |number| strings(number).into_iter().next().unwrap_or_default();
        Ok(Self {
            inputs: strings(NODE_INPUT),
            outputs: strings(NODE_OUTPUT),
            name: one(NODE_NAME),
            op_type: one(NODE_OP_TYPE),
            fields,
        })
    }

    fn int_attribute(&self, name: &str) -> Result<Option<u64>> {
        for field in self.fields.iter().filter(|f| f.number == NODE_ATTRIBUTE) {
            let attribute = fields(field.payload)?;
            let named = attribute
                .iter()
                .any(|f| f.number == ATTRIBUTE_NAME && f.payload == name.as_bytes());
            if named {
                let value = attribute.iter().find(|f| f.number == ATTRIBUTE_INT);
                return value.map(|f| varint(f.payload, &mut 0)).transpose();
            }
        }
        Ok(None)
    }

    /// The node with its first input, first output and name replaced
    fn encode(&self, input: &str, output: &str, name: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let (mut inputs, mut outputs, mut names) = (0, 0, 0);
        for field in &self.fields {
            let replacement = match field.number {
                NODE_INPUT => {
                    inputs += 1;
                    (inputs == 1).then_some((NODE_INPUT, input))
                }
                NODE_OUTPUT => {
                    outputs += 1;
                    (outputs == 1).then_some((NODE_OUTPUT, output))
                }
                NODE_NAME => {
                    names += 1;
                    (names == 1).then_some((NODE_NAME, name))
                }
                _ => None,
            };
            match replacement {
                Some((number, value)) => put_bytes(&mut out, number, value.as_bytes()),
                None => out.extend_from_slice(field.whole),
            }
        }
        out
    }

    fn reads(&self, tensor: &str) -> bool {
        self.inputs.iter().any(|input| input == tensor)
    }

    /**
     * The table this node dequantizes, when it dequantizes a stored table with one scale and one
     * zero point for all of it
     **/
    fn dequantized_table(&self, graph: &[Field<'_>]) -> Result<Option<&str>> {
        if self.op_type != "DequantizeLinear" || self.inputs.len() < 2 || self.outputs.is_empty() {
            return Ok(None);
        }
        if initializer_len(graph, &self.inputs[0])?.is_none() {
            return Ok(None);
        }
        for parameter in &self.inputs[1..] {
            if !parameter.is_empty() && initializer_len(graph, parameter)? != Some(1) {
                return Ok(None);
            }
        }
        Ok(Some(&self.outputs[0]))
    }

    /// Whether this node is a `Gather` of rows from `table` by indices that are not `table`
    fn gathers_from(&self, table: &str) -> bool {
        self.op_type == "Gather"
            && self.inputs.first().map(String::as_str) == Some(table)
            && self.inputs.get(1).map(String::as_str) != Some(table)
    }

    /// This `Gather` reading the int8 table of `dequantize`, then `dequantize` reading its rows
    fn rewire(&self, dequantize: &Self) -> [Vec<u8>; 2] {
        let rows = format!("{}/int8_rows", self.outputs[0]);
        let name = format!("{}_rows", dequantize.name);
        [
            self.encode(&dequantize.inputs[0], &rows, &self.name),
            dequantize.encode(&rows, &self.outputs[0], &name),
        ]
    }
}

/// Elements in the initializer called `name`, or `None` when the graph has no such initializer
fn initializer_len(graph: &[Field<'_>], name: &str) -> Result<Option<u64>> {
    for field in graph.iter().filter(|f| f.number == GRAPH_INITIALIZER) {
        let tensor = fields(field.payload)?;
        if !tensor
            .iter()
            .any(|f| f.number == TENSOR_NAME && f.payload == name.as_bytes())
        {
            continue;
        }
        let mut len = 1u64;
        for dims in tensor.iter().filter(|f| f.number == TENSOR_DIMS) {
            // Dimensions come packed in one field, or one varint per field
            let mut pos = 0;
            while pos < dims.payload.len() {
                len = len.saturating_mul(varint(dims.payload, &mut pos)?);
            }
        }
        return Ok(Some(len));
    }
    Ok(None)
}

/**
 * Moves a `DequantizeLinear` of a stored table behind the `Gather` that reads it. The int8
 * `EmbeddingGemma` graph dequantizes its whole 262,144 x 768 token table into an 805 MB fp32 block
 * on every run, then gathers a few thousand rows from it. With one scale for the table, gathering
 * the int8 rows first and dequantizing the (B, T, 768) result gives the same values. The edit works
 * on the protobuf bytes, since brain has no ONNX crate, and fails when the graph has no such pair
 **/
pub(crate) fn rows_first(model: &[u8]) -> Result<Vec<u8>> {
    let model_fields = fields(model)?;
    let graph_bytes = model_fields
        .iter()
        .find(|f| f.number == MODEL_GRAPH)
        .context("model has no graph")?
        .payload;
    let graph = fields(graph_bytes)?;
    let nodes: Vec<Option<Node<'_>>> = graph
        .iter()
        .map(|f| {
            (f.number == GRAPH_NODE)
                .then(|| Node::parse(f.payload))
                .transpose()
        })
        .collect::<Result<_>>()?;
    let graph_outputs: Vec<String> = graph
        .iter()
        .filter(|f| f.number == GRAPH_OUTPUT)
        .map(|f| {
            fields(f.payload).map(|info| {
                info.iter()
                    .find(|f| f.number == VALUE_INFO_NAME)
                    .map(|f| text(f.payload))
                    .unwrap_or_default()
            })
        })
        .collect::<Result<_>>()?;
    let readers = |tensor: &str| {
        nodes
            .iter()
            .flatten()
            .filter(|node| node.reads(tensor))
            .count()
    };

    // Positions in the graph of a Gather that reads a dequantized table, and of that dequantizer
    let mut lookups: Vec<(usize, usize)> = Vec::new();
    for (d, dequantize) in nodes.iter().enumerate() {
        let Some(dequantize) = dequantize else {
            continue;
        };
        let Some(table) = dequantize.dequantized_table(&graph)? else {
            continue;
        };
        if readers(table) != 1 || graph_outputs.iter().any(|output| output == table) {
            continue;
        }
        let gather = nodes
            .iter()
            .position(|node| node.as_ref().is_some_and(|node| node.gathers_from(table)));
        let Some(g) = gather else {
            continue;
        };
        let axis = match &nodes[g] {
            Some(node) => node.int_attribute("axis")?,
            None => None,
        };
        if axis.is_none_or(|axis| axis == 0) {
            lookups.push((g, d));
        }
    }
    if lookups.is_empty() {
        bail!("no DequantizeLinear table feeds a Gather");
    }

    let mut new_graph = Vec::with_capacity(graph_bytes.len() + 512);
    for (i, field) in graph.iter().enumerate() {
        if lookups.iter().any(|&(_, d)| d == i) {
            continue;
        }
        let Some(&(g, d)) = lookups.iter().find(|&&(g, _)| g == i) else {
            new_graph.extend_from_slice(field.whole);
            continue;
        };
        let (Some(gather), Some(dequantize)) = (&nodes[g], &nodes[d]) else {
            bail!("lookup index is not a node");
        };
        for node in gather.rewire(dequantize) {
            put_bytes(&mut new_graph, GRAPH_NODE, &node);
        }
    }

    let mut out = Vec::with_capacity(model.len() + 512);
    for field in &model_fields {
        if field.number == MODEL_GRAPH {
            put_bytes(&mut out, MODEL_GRAPH, &new_graph);
        } else {
            out.extend_from_slice(field.whole);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string_field(out: &mut Vec<u8>, number: u64, value: &str) {
        put_bytes(out, number, value.as_bytes());
    }

    fn node(
        op_type: &str,
        name: &str,
        inputs: &[&str],
        output: &str,
        axis: Option<u64>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        for input in inputs {
            string_field(&mut out, NODE_INPUT, input);
        }
        string_field(&mut out, NODE_OUTPUT, output);
        string_field(&mut out, NODE_NAME, name);
        string_field(&mut out, NODE_OP_TYPE, op_type);
        if let Some(axis) = axis {
            let mut attribute = Vec::new();
            string_field(&mut attribute, ATTRIBUTE_NAME, "axis");
            put_varint(&mut attribute, ATTRIBUTE_INT << 3);
            put_varint(&mut attribute, axis);
            put_bytes(&mut out, NODE_ATTRIBUTE, &attribute);
        }
        out
    }

    fn initializer(name: &str, dims: &[u64]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut packed = Vec::new();
        for dim in dims {
            put_varint(&mut packed, *dim);
        }
        put_bytes(&mut out, TENSOR_DIMS, &packed);
        string_field(&mut out, TENSOR_NAME, name);
        out
    }

    fn model(scale_dims: &[u64], axis: Option<u64>) -> Vec<u8> {
        let mut graph = Vec::new();
        put_bytes(
            &mut graph,
            GRAPH_INITIALIZER,
            &initializer("table", &[10, 4]),
        );
        put_bytes(
            &mut graph,
            GRAPH_INITIALIZER,
            &initializer("scale", scale_dims),
        );
        put_bytes(&mut graph, GRAPH_INITIALIZER, &initializer("zero", &[1]));
        let dequantize = node(
            "DequantizeLinear",
            "dq",
            &["table", "scale", "zero"],
            "dense",
            None,
        );
        put_bytes(&mut graph, GRAPH_NODE, &dequantize);
        put_bytes(
            &mut graph,
            GRAPH_NODE,
            &node("Gather", "gather", &["dense", "ids"], "rows", axis),
        );
        put_bytes(
            &mut graph,
            GRAPH_NODE,
            &node("Relu", "relu", &["rows"], "out", None),
        );
        let mut info = Vec::new();
        string_field(&mut info, VALUE_INFO_NAME, "out");
        put_bytes(&mut graph, GRAPH_OUTPUT, &info);
        let mut model = Vec::new();
        put_varint(&mut model, 1 << 3);
        put_varint(&mut model, 9);
        put_bytes(&mut model, MODEL_GRAPH, &graph);
        model
    }

    fn graph_nodes(model: &[u8]) -> Vec<Node<'_>> {
        let top = fields(model).unwrap();
        let graph = top.iter().find(|f| f.number == MODEL_GRAPH).unwrap();
        fields(graph.payload)
            .unwrap()
            .iter()
            .filter(|f| f.number == GRAPH_NODE)
            .map(|f| Node::parse(f.payload).unwrap())
            .collect()
    }

    #[test]
    fn the_gather_reads_the_table_and_the_dequantizer_reads_the_rows() {
        let rewritten = rows_first(&model(&[1], None)).unwrap();
        let nodes = graph_nodes(&rewritten);
        let shape: Vec<_> = nodes
            .iter()
            .map(|n| (n.op_type.as_str(), n.inputs.clone(), n.outputs[0].clone()))
            .collect();
        let owned = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            shape,
            vec![
                (
                    "Gather",
                    owned(&["table", "ids"]),
                    "rows/int8_rows".to_string()
                ),
                (
                    "DequantizeLinear",
                    owned(&["rows/int8_rows", "scale", "zero"]),
                    "rows".to_string()
                ),
                ("Relu", owned(&["rows"]), "out".to_string()),
            ]
        );
        assert_eq!(nodes[1].name, "dq_rows");
        assert!(
            rewritten.starts_with(&model(&[1], None)[..2]),
            "other fields are kept"
        );
    }

    #[test]
    fn a_per_channel_scale_or_a_gather_along_another_axis_is_left_alone() {
        let per_channel = rows_first(&model(&[4], None)).unwrap_err();
        assert!(per_channel.to_string().contains("no DequantizeLinear"));
        let columns = rows_first(&model(&[1], Some(1))).unwrap_err();
        assert!(columns.to_string().contains("no DequantizeLinear"));
        assert!(rows_first(&model(&[1], Some(0))).is_ok());
    }

    #[test]
    fn a_model_cut_short_is_an_error() {
        let whole = model(&[1], None);
        assert!(rows_first(&whole[..whole.len() - 3]).is_err());
    }
}
