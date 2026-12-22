//! Evaluator for Hone configuration language
//!
//! The evaluator takes a parsed AST and produces a Value tree.
//! It handles:
//! - Variable bindings and scoping
//! - Expression evaluation
//! - String interpolation
//! - Conditionals and loops
//! - Built-in function calls
//! - Merge semantics for assignment operators

pub mod builtins;
pub mod merge;
pub mod scope;
pub mod value;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexMap;

use crate::errors::{HoneError, HoneResult};
use crate::lexer::token::SourceLocation;
use crate::parser::ast::*;

/// Maps dot-paths (e.g. "spec.replicas") to the source location where that key was defined.
/// Used by the type checker to point errors at the offending value, not the `use` statement.
pub type LocationMap = HashMap<String, SourceLocation>;

/// Lexical environment captured from a module for cross-file user functions.
#[derive(Debug, Clone)]
pub struct CapturedEnv {
    pub vars: HashMap<String, Value>,
    pub imports: HashMap<String, Value>,
    pub fns: HashMap<String, UserFunction>,
    pub module_fns: HashMap<String, HashMap<String, UserFunction>>,
    pub source: String,
}

/// A user-defined function stored in the evaluator
#[derive(Debug, Clone)]
pub struct UserFunction {
    pub params: Vec<String>,
    pub prelude: Vec<BodyItem>,
    pub body: Expr,
    /// Captured lexical environment for imported functions (`None` = current module's preamble scope)
    pub env: Option<Arc<CapturedEnv>>,
}

pub use merge::{merge_values, MergeBuilder, MergeStrategy};
pub use scope::{Scope, ScopeStack};
pub use value::Value;

/// Maximum expression nesting depth before the evaluator bails out
const MAX_EVAL_DEPTH: usize = 128;

/// Evaluator for Hone AST
pub struct Evaluator {
    /// Scope stack for variable bindings
    scopes: ScopeStack,
    /// Source code (for error messages)
    source: String,
    /// Whether env() and file() are allowed
    allow_env: bool,
    /// Paths marked with @unchecked annotations
    unchecked_paths: HashSet<String>,
    /// Current output key path (for tracking @unchecked)
    current_path: Vec<String>,
    /// Variant selections (variant_name -> case_name)
    variant_selections: HashMap<String, String>,
    /// User-defined functions (name -> definition)
    user_functions: HashMap<String, UserFunction>,
    /// Functions exported by whole-imported modules (alias -> (fn_name -> definition))
    module_functions: HashMap<String, HashMap<String, UserFunction>>,
    /// Number of scopes belonging to the current document's preamble (for lexical scoping)
    preamble_scopes_len: usize,
    /// Current recursion depth
    depth: usize,
    /// Maps dot-paths to source locations where keys are defined
    location_map: LocationMap,
}

impl Evaluator {
    /// Create a new evaluator
    pub fn new(source: impl Into<String>) -> Self {
        Self {
            scopes: ScopeStack::new(),
            source: source.into(),
            allow_env: false,
            unchecked_paths: HashSet::new(),
            current_path: Vec::new(),
            variant_selections: HashMap::new(),
            user_functions: HashMap::new(),
            module_functions: HashMap::new(),
            preamble_scopes_len: 1,
            depth: 0,
            location_map: LocationMap::new(),
        }
    }

    /// Set whether env() and file() are allowed
    pub fn set_allow_env(&mut self, allow: bool) {
        self.allow_env = allow;
    }

    /// Set variant selections (variant_name -> case_name)
    pub fn set_variant_selections(&mut self, selections: HashMap<String, String>) {
        self.variant_selections = selections;
    }

    /// Get paths marked with @unchecked
    pub fn unchecked_paths(&self) -> &HashSet<String> {
        &self.unchecked_paths
    }

    /// Get the location map (dot-path -> SourceLocation)
    pub fn location_map(&self) -> &LocationMap {
        &self.location_map
    }

    /// Evaluate policy declarations against the final output value.
    /// Returns a list of (policy_name, level, message) for violations.
    pub fn check_policies(
        &mut self,
        policies: &[PolicyDeclaration],
        output: &Value,
    ) -> HoneResult<Vec<(String, PolicyLevel, String)>> {
        // Inject `output` as a variable in scope
        self.scopes.define("output", output.clone());

        let mut violations = Vec::new();
        for policy in policies {
            let result = self.eval_expr(&policy.condition)?;
            let triggered = match result {
                Value::Bool(b) => b,
                _ => result.is_truthy(),
            };

            if triggered {
                let msg = policy
                    .message
                    .clone()
                    .unwrap_or_else(|| format!("policy '{}' violated", policy.name));
                violations.push((policy.name.clone(), policy.level, msg));
            }
        }
        Ok(violations)
    }

    /// Evaluate a file AST and return the result as a Value.
    ///
    /// Uses a two-pass approach over the preamble:
    /// 1. First pass evaluates let bindings, imports, expects, secrets, etc. — everything
    ///    that defines variables needed by the rest of the file.
    /// 2. Second pass evaluates variant blocks separately, because variant bodies produce
    ///    key-value output that merges into the result object (not variable definitions).
    ///    Variants must run after all let bindings are resolved so they can reference them.
    pub fn evaluate(&mut self, file: &File) -> HoneResult<Value> {
        self.evaluate_with_base(file, None)
    }

    /// Evaluate a file AST on top of an optional `from` base value.
    ///
    /// Seeding the output map with `base` preserves `!:` (replace) and `+:` (append)
    /// semantics across `from` boundaries and nested blocks.
    pub fn evaluate_with_base(&mut self, file: &File, base: Option<Value>) -> HoneResult<Value> {
        // Pass 1: evaluate preamble items (let bindings, imports, etc.)
        for item in &file.preamble {
            self.eval_preamble_item(item)?;
        }
        self.preamble_scopes_len = self.scopes.len();

        // Seed output with base object if present
        let mut result = match base {
            Some(Value::Object(obj)) => obj,
            _ => IndexMap::new(),
        };

        // Pass 2: evaluate variant selections and merge their body items
        for item in &file.preamble {
            if let PreambleItem::Variant(v) = item {
                self.eval_variant(v, &mut result)?;
            }
        }

        for item in &file.body {
            self.eval_body_item(item, &mut result)?;
        }

        Ok(Value::Object(result))
    }

    /// Evaluate a single sub-document on top of an optional `from` base value.
    /// Expects the caller to manage scope push/pop if injecting sub-document imports beforehand,
    /// or call `evaluate_sub_document_scoped` when no extra pre-injection is needed.
    pub fn evaluate_sub_document(
        &mut self,
        doc: &Document,
        base: Option<Value>,
    ) -> HoneResult<(Value, LocationMap, HashSet<String>)> {
        let saved_locations = std::mem::take(&mut self.location_map);
        let saved_unchecked = std::mem::take(&mut self.unchecked_paths);
        let saved_preamble_len = self.preamble_scopes_len;

        let eval_res = (|| -> HoneResult<Value> {
            // Pass 1: evaluate document preamble
            for item in &doc.preamble {
                self.eval_preamble_item(item)?;
            }
            self.preamble_scopes_len = self.scopes.len();

            // Seed output with base object if present
            let mut obj = match base {
                Some(Value::Object(existing)) => existing,
                _ => IndexMap::new(),
            };

            // Pass 2: process variant blocks from sub-document preamble
            for item in &doc.preamble {
                if let PreambleItem::Variant(variant) = item {
                    self.eval_variant(variant, &mut obj)?;
                }
            }

            for item in &doc.body {
                self.eval_body_item(item, &mut obj)?;
            }

            Ok(Value::Object(obj))
        })();

        let doc_locations = std::mem::replace(&mut self.location_map, saved_locations);
        let doc_unchecked = std::mem::replace(&mut self.unchecked_paths, saved_unchecked);
        self.preamble_scopes_len = saved_preamble_len;

        eval_res.map(|v| (v, doc_locations, doc_unchecked))
    }

    /// Push a child scope (also saving/returning function registries for isolated sub-documents)
    pub fn push_scope(&mut self) {
        self.scopes.push();
    }

    /// Pop the current child scope
    pub fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    /// Snapshot current user and module function tables (used to isolate sub-documents)
    pub fn snapshot_functions(
        &self,
    ) -> (
        HashMap<String, UserFunction>,
        HashMap<String, HashMap<String, UserFunction>>,
    ) {
        (self.user_functions.clone(), self.module_functions.clone())
    }

    /// Restore previously snapshotted function tables
    pub fn restore_functions(
        &mut self,
        snapshot: (
            HashMap<String, UserFunction>,
            HashMap<String, HashMap<String, UserFunction>>,
        ),
    ) {
        self.user_functions = snapshot.0;
        self.module_functions = snapshot.1;
    }

    /// Evaluate multiple documents and return them as a vector
    pub fn evaluate_multi(&mut self, file: &File) -> HoneResult<Vec<(Option<String>, Value)>> {
        self.evaluate_multi_with_base(file, None)
    }

    /// Evaluate multiple documents with an optional base value for the main document
    pub fn evaluate_multi_with_base(
        &mut self,
        file: &File,
        base: Option<Value>,
    ) -> HoneResult<Vec<(Option<String>, Value)>> {
        let mut results = Vec::new();

        // Evaluate main document
        let main = self.evaluate_with_base(file, base)?;
        results.push((None, main));

        // Evaluate sub-documents
        for doc in &file.documents {
            let fn_snap = self.snapshot_functions();
            self.scopes.push();
            let doc_res = self.evaluate_sub_document(doc, None);
            self.scopes.pop();
            self.restore_functions(fn_snap);

            let (val, _, _) = doc_res?;
            results.push((doc.name.clone(), val));
        }

        Ok(results)
    }

    /// Evaluate a preamble item
    fn eval_preamble_item(&mut self, item: &PreambleItem) -> HoneResult<()> {
        match item {
            PreambleItem::Let(binding) => {
                let value = self.eval_expr(&binding.value)?;
                self.scopes.define(&binding.name, value);
            }
            PreambleItem::From(_) => {
                // From is handled by the merge engine, not here
                // The resolver already tracked the dependency
            }
            PreambleItem::Import(_) => {
                // Import is handled by the import resolver
                // Values would be injected into scope before evaluation
            }
            PreambleItem::Schema(_) => {
                // Schema definitions are handled by the type checker
            }
            PreambleItem::TypeAlias(_) => {
                // Type aliases are handled by the type checker
            }
            PreambleItem::Use(_) => {
                // Use statements are handled by the type checker
            }
            PreambleItem::Variant(_) => {
                // Variants are handled separately via eval_variant
            }
            PreambleItem::Expect(expect) => {
                self.eval_expect(expect)?;
            }
            PreambleItem::Secret(secret) => {
                self.eval_secret(secret)?;
            }
            PreambleItem::Policy(_) => {
                // Policies are evaluated post-compilation by the compiler
            }
            PreambleItem::FnDef(fn_def) => {
                self.user_functions.insert(
                    fn_def.name.clone(),
                    UserFunction {
                        params: fn_def.params.clone(),
                        prelude: fn_def.prelude.clone(),
                        body: fn_def.body.clone(),
                        env: None,
                    },
                );
            }
        }
        Ok(())
    }

    /// Evaluate an expect declaration: validate args or apply defaults
    fn eval_expect(&mut self, expect: &ExpectDeclaration) -> HoneResult<()> {
        // The path must start with "args"
        if expect.path.is_empty() || expect.path[0] != "args" {
            return Err(HoneError::TypeMismatch {
                src: self.source.clone(),
                span: (expect.location.offset, expect.location.length).into(),
                expected: "args.name".to_string(),
                found: expect.path.join("."),
                help: "expect declarations must start with 'args', e.g.: expect args.env: string"
                    .to_string(),
            });
        }

        let arg_path = &expect.path[1..]; // skip "args"
        if arg_path.is_empty() {
            return Err(HoneError::TypeMismatch {
                src: self.source.clone(),
                span: (expect.location.offset, expect.location.length).into(),
                expected: "args.name".to_string(),
                found: "args".to_string(),
                help: "expect needs a field name after 'args', e.g.: expect args.env: string"
                    .to_string(),
            });
        }

        // Look up the value in args
        let current_value = self.scopes.get("args").and_then(|args| {
            let mut v = args.clone();
            for part in arg_path {
                match v {
                    Value::Object(ref obj) => {
                        v = obj.get(part)?.clone();
                    }
                    _ => return None,
                }
            }
            Some(v)
        });

        // Validate declared expect type name upfront so typos (e.g. `strng`) fail loudly
        let valid_expect_type = matches!(
            expect.type_name.as_str(),
            "string" | "int" | "float" | "bool" | "array" | "object" | "any"
        );
        if !valid_expect_type {
            return Err(HoneError::TypeMismatch {
                src: self.source.clone(),
                span: (expect.location.offset, expect.location.length).into(),
                expected: "one of: string, int, float, bool, array, object, any".to_string(),
                found: expect.type_name.clone(),
                help: format!(
                    "unknown expect type '{}'; valid types are string, int, float, bool, array, object, any",
                    expect.type_name
                ),
            });
        }

        match current_value {
            Some(value) => {
                // Value exists - validate type
                let type_ok = match expect.type_name.as_str() {
                    "string" => matches!(value, Value::String(_)),
                    "int" => matches!(value, Value::Int(_)),
                    "float" => matches!(value, Value::Float(_) | Value::Int(_)),
                    "bool" => matches!(value, Value::Bool(_)),
                    "array" => matches!(value, Value::Array(_)),
                    "object" => matches!(value, Value::Object(_)),
                    "any" => true,
                    _ => unreachable!("validated above"),
                };
                if !type_ok {
                    return Err(HoneError::TypeMismatch {
                        src: self.source.clone(),
                        span: (expect.location.offset, expect.location.length).into(),
                        expected: expect.type_name.clone(),
                        found: format!("{} (value: {})", value.type_name(), value),
                        help: format!(
                            "pass the correct type: --set {}=<{}>",
                            arg_path.join("."),
                            expect.type_name
                        ),
                    });
                }
            }
            None => {
                // Value not provided
                if let Some(ref default_expr) = expect.default {
                    // Apply default: inject into args object
                    let default_value = self.eval_expr(default_expr)?;
                    let mut args = self
                        .scopes
                        .get("args")
                        .cloned()
                        .unwrap_or_else(|| Value::Object(IndexMap::new()));
                    // Navigate/create the nested path and set the value
                    {
                        let mut current = &mut args;
                        for (i, part) in arg_path.iter().enumerate() {
                            if i == arg_path.len() - 1 {
                                if let Value::Object(ref mut obj) = current {
                                    obj.insert(part.clone(), default_value.clone());
                                }
                            } else if let Value::Object(ref mut obj) = current {
                                if !obj.contains_key(part.as_str()) {
                                    obj.insert(part.clone(), Value::Object(IndexMap::new()));
                                }
                                current = obj.get_mut(part.as_str()).unwrap();
                            }
                        }
                    }
                    self.scopes.define("args", args);
                } else {
                    // No default, no value: error
                    let path_str = expect.path.join(".");
                    let arg_name = arg_path.join(".");
                    return Err(HoneError::TypeMismatch {
                        src: self.source.clone(),
                        span: (expect.location.offset, expect.location.length).into(),
                        expected: format!("{}: {}", path_str, expect.type_name),
                        found: "not provided".to_string(),
                        help: format!("provide a value: --set {}=<{}>", arg_name, expect.type_name),
                    });
                }
            }
        }
        Ok(())
    }

    /// Evaluate a secret declaration: define as placeholder string
    fn eval_secret(&mut self, secret: &SecretDeclaration) -> HoneResult<()> {
        let placeholder = format!("<SECRET:{}>", secret.provider);
        self.scopes.define(&secret.name, Value::String(placeholder));
        Ok(())
    }

    /// Evaluate a variant definition, selecting the appropriate case
    fn eval_variant(
        &mut self,
        variant: &VariantDefinition,
        target: &mut IndexMap<String, Value>,
    ) -> HoneResult<()> {
        // Find the selected case
        let selected_name = self.variant_selections.get(&variant.name).cloned();

        let case = match selected_name {
            Some(ref name) => variant
                .cases
                .iter()
                .find(|c| &c.name == name)
                .ok_or_else(|| {
                    let valid: Vec<_> = variant.cases.iter().map(|c| c.name.as_str()).collect();
                    HoneError::TypeMismatch {
                        src: self.source.clone(),
                        span: (variant.location.offset, variant.location.length).into(),
                        expected: format!("one of: {}", valid.join(", ")),
                        found: name.clone(),
                        help: format!(
                            "valid cases for variant '{}': {}",
                            variant.name,
                            valid.join(", ")
                        ),
                    }
                })?,
            None => {
                // Try to find a default case
                variant.cases.iter().find(|c| c.is_default).ok_or_else(|| {
                    let valid: Vec<_> = variant.cases.iter().map(|c| c.name.as_str()).collect();
                    HoneError::TypeMismatch {
                        src: self.source.clone(),
                        span: (variant.location.offset, variant.location.length).into(),
                        expected: format!("--variant {}=<case>", variant.name),
                        found: "no selection".to_string(),
                        help: format!(
                            "variant '{}' has no default case. specify with: --variant {}={}",
                            variant.name,
                            variant.name,
                            valid.join("|")
                        ),
                    }
                })?
            }
        };

        // Evaluate the selected case's body items
        for item in &case.body {
            self.eval_body_item(item, target)?;
        }

        Ok(())
    }

    /// Evaluate a body item into an object
    fn eval_body_item(
        &mut self,
        item: &BodyItem,
        target: &mut IndexMap<String, Value>,
    ) -> HoneResult<()> {
        match item {
            BodyItem::KeyValue(kv) => {
                let key = self.eval_key(&kv.key)?;
                self.current_path.push(key.clone());
                let path_str = self.current_path.join(".");
                self.location_map.insert(path_str, kv.location.clone());

                // When assigning an inline object literal with `:` over an existing object,
                // evaluate into the existing object so nested `!:` and `+:` operators apply.
                if matches!(kv.op, AssignOp::Colon) {
                    if let Expr::Object(ref obj_expr) = kv.value {
                        if let Some(Value::Object(existing_obj)) = target.get(&key).cloned() {
                            let merged = self.eval_object_with_base(obj_expr, existing_obj)?;
                            self.current_path.pop();
                            target.insert(key, merged);
                            return Ok(());
                        }
                    }
                }

                let value = self.eval_expr(&kv.value)?;
                self.current_path.pop();

                // Determine merge strategy from assignment operator
                let strategy = match kv.op {
                    AssignOp::Colon => MergeStrategy::Normal,
                    AssignOp::Append => MergeStrategy::Append,
                    AssignOp::Replace => MergeStrategy::Replace,
                };

                // Apply merge strategy
                match target.get(&key).cloned() {
                    Some(existing) => {
                        // Validate append operator usage
                        if matches!(kv.op, AssignOp::Append)
                            && !matches!(
                                (&existing, &value),
                                (Value::Array(_), Value::Array(_))
                                    | (Value::Object(_), Value::Object(_))
                            )
                        {
                            return Err(HoneError::TypeMismatch {
                                src: self.source.clone(),
                                span: (kv.location.offset, kv.location.length).into(),
                                expected: "array or object".to_string(),
                                found: value.type_name().to_string(),
                                help: "+: (append) requires both sides to be arrays or objects"
                                    .to_string(),
                            });
                        }
                        let merged = merge_values(existing, value, strategy);
                        target.insert(key, merged);
                    }
                    None => {
                        target.insert(key, value);
                    }
                }
            }
            BodyItem::Block(block) => {
                // Block is shorthand for key: { ... }.
                // Seed with existing object if present so nested `!:` and `+:` apply over inherited keys.
                self.current_path.push(block.name.clone());
                let path_str = self.current_path.join(".");
                self.location_map.insert(path_str, block.location.clone());
                self.scopes.push();
                let mut obj = match target.get(&block.name).cloned() {
                    Some(Value::Object(existing)) => existing,
                    _ => IndexMap::new(),
                };
                for item in &block.items {
                    self.eval_body_item(item, &mut obj)?;
                }
                self.scopes.pop();
                self.current_path.pop();

                target.insert(block.name.clone(), Value::Object(obj));
            }
            BodyItem::When(when) => {
                self.eval_when_body(when, target)?;
            }
            BodyItem::For(for_loop) => {
                // For loops at body level deep-merge key-value pairs into the target object
                let results = self.eval_for_in_array(for_loop)?;
                for result in results {
                    if let Value::Object(obj) = result {
                        for (k, v) in obj {
                            match target.get(&k).cloned() {
                                Some(existing) => {
                                    let merged = merge_values(existing, v, MergeStrategy::Normal);
                                    target.insert(k, merged);
                                }
                                None => {
                                    target.insert(k, v);
                                }
                            }
                        }
                    }
                }
            }
            BodyItem::Assert(assert) => {
                let condition = self.eval_expr(&assert.condition)?;
                if !condition.is_truthy() {
                    let message = if let Some(ref msg_expr) = assert.message {
                        let msg = self.eval_expr(msg_expr)?;
                        msg.as_str().unwrap_or("assertion failed").to_string()
                    } else {
                        "assertion failed".to_string()
                    };

                    // Build help text with variable values
                    let condition_display = assert.condition.display();
                    let variables = assert.condition.collect_variables();
                    let mut help_parts = Vec::new();
                    for var_name in &variables {
                        // Try to resolve the variable value for context
                        if let Some(val) = self.try_resolve_display_value(var_name) {
                            help_parts.push(format!("{} = {}", var_name, val));
                        }
                    }
                    let help = if help_parts.is_empty() {
                        format!("condition evaluated to false: {}", condition_display)
                    } else {
                        format!("where {}", help_parts.join(", "))
                    };

                    return Err(HoneError::AssertionFailed {
                        src: self.source.clone(),
                        span: (assert.location.offset, assert.location.length).into(),
                        condition: condition_display,
                        message,
                        help,
                    });
                }
            }
            BodyItem::Let(binding) => {
                let value = self.eval_expr(&binding.value)?;
                self.scopes.define(&binding.name, value);
            }
            BodyItem::Spread(spread) => {
                let value = self.eval_expr(&spread.expr)?;
                if let Value::Object(obj) = value {
                    for (k, v) in obj {
                        let path_str = if self.current_path.is_empty() {
                            k.clone()
                        } else {
                            format!("{}.{}", self.current_path.join("."), k)
                        };
                        self.location_map.insert(path_str, spread.location.clone());
                        match target.get(&k).cloned() {
                            Some(existing) => {
                                let merged = merge_values(existing, v, MergeStrategy::Normal);
                                target.insert(k, merged);
                            }
                            None => {
                                target.insert(k, v);
                            }
                        }
                    }
                } else {
                    return Err(HoneError::TypeMismatch {
                        src: self.source.clone(),
                        span: (spread.location.offset, spread.location.length).into(),
                        expected: "object".to_string(),
                        found: value.type_name().to_string(),
                        help: "spread (...) in object context requires an object".to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Evaluate a key
    fn eval_key(&mut self, key: &Key) -> HoneResult<String> {
        match key {
            Key::Ident(name) => Ok(name.clone()),
            Key::String(s) => Ok(s.clone()),
            Key::Computed(expr) => {
                let value = self.eval_expr(expr)?;
                match value {
                    Value::String(s) => Ok(s),
                    Value::Int(n) => Ok(n.to_string()),
                    other => Err(HoneError::TypeMismatch {
                        src: self.source.clone(),
                        span: (expr.location().offset, expr.location().length).into(),
                        expected: "string or int".to_string(),
                        found: other.type_name().to_string(),
                        help: "computed keys must evaluate to string or int".to_string(),
                    }),
                }
            }
        }
    }

    /// Evaluate an expression
    pub fn eval_expr(&mut self, expr: &Expr) -> HoneResult<Value> {
        self.depth += 1;
        if self.depth > MAX_EVAL_DEPTH {
            let loc = expr.location();
            self.depth -= 1;
            return Err(HoneError::RecursionLimitExceeded {
                src: self.source.clone(),
                span: (loc.offset, loc.length).into(),
                help: format!(
                    "expression nesting exceeds maximum depth of {}; simplify your configuration or split it into smaller files",
                    MAX_EVAL_DEPTH
                ),
            });
        }
        let result = self.eval_expr_inner(expr);
        self.depth -= 1;
        result
    }

    fn eval_expr_inner(&mut self, expr: &Expr) -> HoneResult<Value> {
        match expr {
            Expr::Null(_) => Ok(Value::Null),
            Expr::Bool(b, _) => Ok(Value::Bool(*b)),
            Expr::Integer(n, _) => Ok(Value::Int(*n)),
            Expr::Float(n, _) => Ok(Value::Float(*n)),
            Expr::String(s) => self.eval_string_expr(s),
            Expr::Ident(name, loc) => self.eval_ident(name, loc),
            Expr::Path(path) => self.eval_path(path),
            Expr::Array(arr) => self.eval_array(arr),
            Expr::Object(obj) => self.eval_object(obj),
            Expr::Binary(bin) => self.eval_binary(bin),
            Expr::Unary(unary) => self.eval_unary(unary),
            Expr::Call(call) => self.eval_call(call),
            Expr::Index(idx) => self.eval_index(idx),
            Expr::FieldAccess(fa) => self.eval_field_access(fa),
            Expr::Conditional(cond) => self.eval_conditional(cond),
            Expr::Annotated(ann) => {
                // Record @unchecked paths for the type checker to skip
                if ann.constraint.name == "unchecked" {
                    let path = self.current_path.join(".");
                    if !path.is_empty() {
                        self.unchecked_paths.insert(path);
                    }
                }
                // Type annotations are checked by the type checker
                // Here we just evaluate the expression
                self.eval_expr(&ann.expr)
            }
            Expr::Paren(inner, _) => self.eval_expr(inner),
            Expr::For(for_loop) => self.eval_for_expr(for_loop),
            Expr::When(when) => self.eval_when_expr(when),
        }
    }

    /// Evaluate a string expression (with potential interpolation)
    fn eval_string_expr(&mut self, expr: &StringExpr) -> HoneResult<Value> {
        let mut result = String::new();

        for part in &expr.parts {
            match part {
                StringPart::Literal(s) => result.push_str(s),
                StringPart::Interpolation(e) => {
                    let value = self.eval_expr(e)?;
                    result.push_str(&value.to_string());
                }
            }
        }

        Ok(Value::String(result))
    }

    /// Evaluate an identifier reference
    fn eval_ident(&self, name: &str, loc: &SourceLocation) -> HoneResult<Value> {
        if let Some(value) = self.scopes.get(name) {
            Ok(value.clone())
        } else {
            let available = self.scopes.available_names();
            let help = crate::errors::undefined_variable_help(name, &available);
            Err(HoneError::undefined_variable(
                self.source.clone(),
                loc,
                name,
                help,
            ))
        }
    }

    /// Evaluate a path expression (a.b.c)
    fn eval_path(&mut self, path: &PathExpr) -> HoneResult<Value> {
        if path.parts.is_empty() {
            return Err(HoneError::unexpected_token(
                self.source.clone(),
                &path.location,
                "path",
                "empty path",
                "path expressions must have at least one part",
            ));
        }

        // Get the first part (must be an identifier)
        let first = match &path.parts[0] {
            PathPart::Ident(name) => name,
            PathPart::Index(_) => {
                return Err(HoneError::unexpected_token(
                    self.source.clone(),
                    &path.location,
                    "identifier",
                    "index",
                    "path must start with an identifier",
                ));
            }
        };

        // Look up the base value
        let mut current = self.eval_ident(first, &path.location)?;

        // Navigate through remaining parts
        for (_i, part) in path.parts.iter().enumerate().skip(1) {
            match part {
                PathPart::Ident(name) => {
                    current = match current {
                        Value::Object(ref obj) => obj.get(name).cloned().unwrap_or(Value::Null),
                        _ => {
                            return Err(HoneError::TypeMismatch {
                                src: self.source.clone(),
                                span: (path.location.offset, path.location.length).into(),
                                expected: "object".to_string(),
                                found: current.type_name().to_string(),
                                help: format!("cannot access .{} on {}", name, current.type_name()),
                            });
                        }
                    };
                }
                PathPart::Index(idx_expr) => {
                    let idx = self.eval_expr(idx_expr)?;
                    current = match (&current, &idx) {
                        (Value::Array(arr), Value::Int(i)) => {
                            let i = *i as usize;
                            if i < arr.len() {
                                arr[i].clone()
                            } else {
                                return Err(HoneError::TypeMismatch {
                                    src: self.source.clone(),
                                    span: (path.location.offset, path.location.length).into(),
                                    expected: format!("index < {}", arr.len()),
                                    found: i.to_string(),
                                    help: "array index out of bounds".to_string(),
                                });
                            }
                        }
                        (Value::Object(obj), Value::String(key)) => {
                            obj.get(key).cloned().unwrap_or(Value::Null)
                        }
                        _ => {
                            return Err(HoneError::TypeMismatch {
                                src: self.source.clone(),
                                span: (path.location.offset, path.location.length).into(),
                                expected: "array with int index or object with string key"
                                    .to_string(),
                                found: format!("{}[{}]", current.type_name(), idx.type_name()),
                                help: "invalid indexing".to_string(),
                            });
                        }
                    };
                }
            }
        }

        Ok(current)
    }

    /// Evaluate an array literal
    fn eval_array(&mut self, arr: &ArrayExpr) -> HoneResult<Value> {
        let mut result = Vec::new();

        for elem in &arr.elements {
            match elem {
                ArrayElement::Expr(e) => {
                    result.push(self.eval_expr(e)?);
                }
                ArrayElement::Spread(e) => {
                    let value = self.eval_expr(e)?;
                    if let Value::Array(items) = value {
                        result.extend(items);
                    } else {
                        return Err(HoneError::TypeMismatch {
                            src: self.source.clone(),
                            span: (e.location().offset, e.location().length).into(),
                            expected: "array".to_string(),
                            found: value.type_name().to_string(),
                            help: "spread (...) requires an array".to_string(),
                        });
                    }
                }
                ArrayElement::For(for_loop) => {
                    let items = self.eval_for_in_array(for_loop)?;
                    result.extend(items);
                }
                ArrayElement::When(when) => {
                    self.eval_when_array(when, &mut result)?;
                }
            }
        }

        Ok(Value::Array(result))
    }

    /// Evaluate an object literal
    fn eval_object(&mut self, obj: &ObjectExpr) -> HoneResult<Value> {
        self.eval_object_with_base(obj, IndexMap::new())
    }

    /// Evaluate an object literal on top of an existing map (preserves nested `!:` / `+:` merge ops)
    fn eval_object_with_base(
        &mut self,
        obj: &ObjectExpr,
        mut result: IndexMap<String, Value>,
    ) -> HoneResult<Value> {
        self.scopes.push();

        for item in &obj.items {
            self.eval_body_item(item, &mut result)?;
        }

        self.scopes.pop();
        Ok(Value::Object(result))
    }

    /// Evaluate a for loop in array context
    fn eval_for_in_array(&mut self, for_loop: &ForLoop) -> HoneResult<Vec<Value>> {
        enum IterEntry {
            Array(usize, Value),
            Object(String, Value),
        }

        let iterable = self.eval_expr(&for_loop.iterable)?;
        let items: Vec<IterEntry> = match iterable {
            Value::Array(arr) => arr
                .into_iter()
                .enumerate()
                .map(|(i, v)| IterEntry::Array(i, v))
                .collect(),
            Value::Object(obj) => obj
                .into_iter()
                .map(|(k, v)| IterEntry::Object(k, v))
                .collect(),
            other => {
                return Err(HoneError::TypeMismatch {
                    src: self.source.clone(),
                    span: (for_loop.location.offset, for_loop.location.length).into(),
                    expected: "array or object".to_string(),
                    found: other.type_name().to_string(),
                    help: "for loop requires an iterable".to_string(),
                });
            }
        };

        let mut result = Vec::new();

        for entry in items {
            self.scopes.push();

            // Bind loop variable(s) based on the actual iterable kind
            match (&for_loop.binding, entry) {
                (ForBinding::Single(name), IterEntry::Array(_, item)) => {
                    self.scopes.define(name, item);
                }
                (ForBinding::Single(name), IterEntry::Object(k, v)) => {
                    let mut pair = IndexMap::new();
                    pair.insert("key".to_string(), Value::String(k));
                    pair.insert("value".to_string(), v);
                    self.scopes.define(name, Value::Object(pair));
                }
                (ForBinding::Pair(idx_name, val_name), IterEntry::Array(idx, item)) => {
                    self.scopes.define(idx_name, Value::Int(idx as i64));
                    self.scopes.define(val_name, item);
                }
                (ForBinding::Pair(k_name, v_name), IterEntry::Object(k, v)) => {
                    self.scopes.define(k_name, Value::String(k));
                    self.scopes.define(v_name, v);
                }
            }

            // Optional `when` filter clause
            if let Some(ref filter_expr) = for_loop.filter {
                let keep = self.eval_expr(filter_expr)?;
                if !keep.is_truthy() {
                    self.scopes.pop();
                    continue;
                }
            }

            // Evaluate body
            match &for_loop.body {
                ForBody::Expr(e) => {
                    result.push(self.eval_expr(e)?);
                }
                ForBody::Object(items) => {
                    let mut obj = IndexMap::new();
                    for item in items {
                        self.eval_body_item(item, &mut obj)?;
                    }
                    result.push(Value::Object(obj));
                }
                ForBody::Block(items, expr) => {
                    let mut obj = IndexMap::new();
                    for item in items {
                        self.eval_body_item(item, &mut obj)?;
                    }
                    result.push(self.eval_expr(expr)?);
                }
            }

            self.scopes.pop();
        }

        Ok(result)
    }

    /// Evaluate a for expression
    fn eval_for_expr(&mut self, for_loop: &ForLoop) -> HoneResult<Value> {
        let items = self.eval_for_in_array(for_loop)?;
        Ok(Value::Array(items))
    }

    /// Evaluate a binary expression
    fn eval_binary(&mut self, bin: &BinaryExpr) -> HoneResult<Value> {
        let left = self.eval_expr(&bin.left)?;

        // Short-circuit evaluation for && and ||
        match bin.op {
            BinaryOp::And => {
                if !left.is_truthy() {
                    return Ok(Value::Bool(false));
                }
                let right = self.eval_expr(&bin.right)?;
                return Ok(Value::Bool(right.is_truthy()));
            }
            BinaryOp::Or => {
                if left.is_truthy() {
                    return Ok(Value::Bool(true));
                }
                let right = self.eval_expr(&bin.right)?;
                return Ok(Value::Bool(right.is_truthy()));
            }
            BinaryOp::NullCoalesce => {
                if !left.is_null() {
                    return Ok(left);
                }
                return self.eval_expr(&bin.right);
            }
            _ => {}
        }

        let right = self.eval_expr(&bin.right)?;

        match bin.op {
            BinaryOp::Add => self.eval_add(&left, &right, &bin.location),
            BinaryOp::Sub => self.eval_sub(&left, &right, &bin.location),
            BinaryOp::Mul => self.eval_mul(&left, &right, &bin.location),
            BinaryOp::Div => self.eval_div(&left, &right, &bin.location),
            BinaryOp::Mod => self.eval_mod(&left, &right, &bin.location),
            BinaryOp::Eq => Ok(Value::Bool(left.equals(&right))),
            BinaryOp::NotEq => Ok(Value::Bool(!left.equals(&right))),
            BinaryOp::Lt => self.eval_comparison(&left, &right, |a, b| a < b, &bin.location),
            BinaryOp::Gt => self.eval_comparison(&left, &right, |a, b| a > b, &bin.location),
            BinaryOp::LtEq => self.eval_comparison(&left, &right, |a, b| a <= b, &bin.location),
            BinaryOp::GtEq => self.eval_comparison(&left, &right, |a, b| a >= b, &bin.location),
            BinaryOp::And | BinaryOp::Or | BinaryOp::NullCoalesce => {
                unreachable!("handled above")
            }
        }
    }

    /// Shared numeric arithmetic: dispatches Int*Int (checked), Float*Float,
    /// Int*Float, and Float*Int cases. Returns None for non-numeric operands.
    fn eval_numeric(
        &self,
        left: &Value,
        right: &Value,
        loc: &SourceLocation,
        op_sym: &str,
        checked_int: fn(i64, i64) -> Option<i64>,
        float_op: fn(f64, f64) -> f64,
    ) -> HoneResult<Option<Value>> {
        match (left, right) {
            (Value::Int(a), Value::Int(b)) => {
                let result = checked_int(*a, *b).map(Value::Int).ok_or_else(|| {
                    HoneError::ArithmeticOverflow {
                        src: self.source.clone(),
                        span: (loc.offset, loc.length).into(),
                        operation: format!("{} {} {}", a, op_sym, b),
                        help: "integer overflow: result exceeds i64 range".to_string(),
                    }
                })?;
                Ok(Some(result))
            }
            (Value::Float(a), Value::Float(b)) => Ok(Some(Value::Float(float_op(*a, *b)))),
            (Value::Int(a), Value::Float(b)) => Ok(Some(Value::Float(float_op(*a as f64, *b)))),
            (Value::Float(a), Value::Int(b)) => Ok(Some(Value::Float(float_op(*a, *b as f64)))),
            _ => Ok(None),
        }
    }

    fn eval_add(&self, left: &Value, right: &Value, loc: &SourceLocation) -> HoneResult<Value> {
        if let Some(result) =
            self.eval_numeric(left, right, loc, "+", i64::checked_add, |a, b| a + b)?
        {
            return Ok(result);
        }
        match (left, right) {
            (Value::String(a), Value::String(b)) => Ok(Value::String(format!("{}{}", a, b))),
            (Value::Array(a), Value::Array(b)) => {
                let mut result = a.clone();
                result.extend(b.clone());
                Ok(Value::Array(result))
            }
            _ => Err(HoneError::TypeMismatch {
                src: self.source.clone(),
                span: (loc.offset, loc.length).into(),
                expected: "numbers, strings, or arrays".to_string(),
                found: format!("{} + {}", left.type_name(), right.type_name()),
                help: "cannot add these types".to_string(),
            }),
        }
    }

    fn eval_sub(&self, left: &Value, right: &Value, loc: &SourceLocation) -> HoneResult<Value> {
        self.eval_numeric(left, right, loc, "-", i64::checked_sub, |a, b| a - b)?
            .ok_or_else(|| HoneError::TypeMismatch {
                src: self.source.clone(),
                span: (loc.offset, loc.length).into(),
                expected: "numbers".to_string(),
                found: format!("{} - {}", left.type_name(), right.type_name()),
                help: "cannot subtract these types".to_string(),
            })
    }

    fn eval_mul(&self, left: &Value, right: &Value, loc: &SourceLocation) -> HoneResult<Value> {
        self.eval_numeric(left, right, loc, "*", i64::checked_mul, |a, b| a * b)?
            .ok_or_else(|| HoneError::TypeMismatch {
                src: self.source.clone(),
                span: (loc.offset, loc.length).into(),
                expected: "numbers".to_string(),
                found: format!("{} * {}", left.type_name(), right.type_name()),
                help: "cannot multiply these types".to_string(),
            })
    }

    fn eval_div(&self, left: &Value, right: &Value, loc: &SourceLocation) -> HoneResult<Value> {
        // Check for division by zero
        let is_zero = match right {
            Value::Int(0) => true,
            Value::Float(n) if *n == 0.0 => true,
            _ => false,
        };
        if is_zero {
            return Err(HoneError::DivisionByZero {
                src: self.source.clone(),
                span: (loc.offset, loc.length).into(),
            });
        }

        self.eval_numeric(left, right, loc, "/", i64::checked_div, |a, b| a / b)?
            .ok_or_else(|| HoneError::TypeMismatch {
                src: self.source.clone(),
                span: (loc.offset, loc.length).into(),
                expected: "numbers".to_string(),
                found: format!("{} / {}", left.type_name(), right.type_name()),
                help: "cannot divide these types".to_string(),
            })
    }

    fn eval_mod(&self, left: &Value, right: &Value, loc: &SourceLocation) -> HoneResult<Value> {
        match (left, right) {
            (Value::Int(a), Value::Int(b)) => {
                if *b == 0 {
                    Err(HoneError::DivisionByZero {
                        src: self.source.clone(),
                        span: (loc.offset, loc.length).into(),
                    })
                } else {
                    a.checked_rem(*b)
                        .map(Value::Int)
                        .ok_or_else(|| HoneError::ArithmeticOverflow {
                            src: self.source.clone(),
                            span: (loc.offset, loc.length).into(),
                            operation: format!("{} % {}", a, b),
                            help: "integer overflow: i64::MIN % -1 overflows".to_string(),
                        })
                }
            }
            _ => Err(HoneError::TypeMismatch {
                src: self.source.clone(),
                span: (loc.offset, loc.length).into(),
                expected: "integers".to_string(),
                found: format!("{} % {}", left.type_name(), right.type_name()),
                help: "modulo requires integers".to_string(),
            }),
        }
    }

    fn eval_comparison<F>(
        &self,
        left: &Value,
        right: &Value,
        op: F,
        loc: &SourceLocation,
    ) -> HoneResult<Value>
    where
        F: Fn(f64, f64) -> bool,
    {
        match (left.to_number(), right.to_number()) {
            (Some(a), Some(b)) => Ok(Value::Bool(op(a, b))),
            _ => {
                // String comparison: convert Ordering to i32 (-1/0/1) then to f64
                // so we can reuse the same `op` closure (e.g. PartialOrd::lt on f64).
                // Comparing the ordering-as-number against 0.0 maps < => -1<0, > => 1>0, etc.
                match (left, right) {
                    (Value::String(a), Value::String(b)) => {
                        Ok(Value::Bool(op(a.cmp(b) as i32 as f64, 0.0)))
                    }
                    _ => Err(HoneError::TypeMismatch {
                        src: self.source.clone(),
                        span: (loc.offset, loc.length).into(),
                        expected: "comparable values".to_string(),
                        found: format!("{} vs {}", left.type_name(), right.type_name()),
                        help: "cannot compare these types".to_string(),
                    }),
                }
            }
        }
    }

    /// Evaluate a unary expression
    fn eval_unary(&mut self, unary: &UnaryExpr) -> HoneResult<Value> {
        let operand = self.eval_expr(&unary.operand)?;

        match unary.op {
            UnaryOp::Not => Ok(Value::Bool(!operand.is_truthy())),
            UnaryOp::Neg => {
                match operand {
                    Value::Int(n) => n.checked_neg().map(Value::Int).ok_or_else(|| {
                        HoneError::ArithmeticOverflow {
                            src: self.source.clone(),
                            span: (unary.location.offset, unary.location.length).into(),
                            operation: format!("-{}", n),
                            help: "integer overflow: negating i64::MIN overflows".to_string(),
                        }
                    }),
                    Value::Float(n) => Ok(Value::Float(-n)),
                    _ => Err(HoneError::TypeMismatch {
                        src: self.source.clone(),
                        span: (unary.location.offset, unary.location.length).into(),
                        expected: "number".to_string(),
                        found: operand.type_name().to_string(),
                        help: "unary minus requires a number".to_string(),
                    }),
                }
            }
        }
    }

    /// Evaluate a function call
    fn eval_call(&mut self, call: &CallExpr) -> HoneResult<Value> {
        // Resolve function target: either a bare function name or a module-qualified `alias.fn`
        enum CallTarget {
            Direct(String),
            Module(String, String),
        }

        let target = match &*call.func {
            Expr::Ident(name, _) => CallTarget::Direct(name.clone()),
            Expr::Path(path) => match path.parts.as_slice() {
                [PathPart::Ident(name)] => CallTarget::Direct(name.clone()),
                [PathPart::Ident(alias), PathPart::Ident(name)] => {
                    CallTarget::Module(alias.clone(), name.clone())
                }
                _ => {
                    return Err(HoneError::TypeMismatch {
                        src: self.source.clone(),
                        span: (call.location.offset, call.location.length).into(),
                        expected: "function name or module.function".to_string(),
                        found: "path expression".to_string(),
                        help: "only named functions and imported module functions (alias.fn) can be called".to_string(),
                    });
                }
            },
            Expr::FieldAccess(fa) if !fa.optional => match &*fa.base {
                Expr::Ident(alias, _) => CallTarget::Module(alias.clone(), fa.field.clone()),
                _ => {
                    return Err(HoneError::TypeMismatch {
                        src: self.source.clone(),
                        span: (call.location.offset, call.location.length).into(),
                        expected: "function name or module.function".to_string(),
                        found: "field access expression".to_string(),
                        help: "method calls on arbitrary values are not supported".to_string(),
                    });
                }
            },
            _ => {
                return Err(HoneError::TypeMismatch {
                    src: self.source.clone(),
                    span: (call.location.offset, call.location.length).into(),
                    expected: "function name".to_string(),
                    found: "expression".to_string(),
                    help: "only named function calls are supported".to_string(),
                });
            }
        };

        // Evaluate arguments in caller's scope before invoking target
        let args: Vec<Value> = call
            .args
            .iter()
            .map(|a| self.eval_expr(a))
            .collect::<HoneResult<_>>()?;

        match target {
            CallTarget::Module(alias, fn_name) => {
                if let Some(mod_fns) = self.module_functions.get(&alias) {
                    if let Some(user_fn) = mod_fns.get(&fn_name).cloned() {
                        let display_name = format!("{}.{}", alias, fn_name);
                        return self.invoke_user_function(
                            &display_name,
                            user_fn,
                            args,
                            &call.location,
                        );
                    }
                }
                let available: Vec<String> = self
                    .module_functions
                    .get(&alias)
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default();
                let help = if !available.is_empty() {
                    crate::errors::undefined_variable_help(&fn_name, &available)
                } else {
                    format!(
                        "'{}' has no exported function '{}' (method calls on values are not supported)",
                        alias, fn_name
                    )
                };
                Err(HoneError::UndefinedVariable {
                    src: self.source.clone(),
                    span: (call.location.offset, call.location.length).into(),
                    name: format!("{}.{}", alias, fn_name),
                    help,
                })
            }
            CallTarget::Direct(func_name) => {
                // Check user-defined functions first
                if let Some(user_fn) = self.user_functions.get(&func_name).cloned() {
                    return self.invoke_user_function(&func_name, user_fn, args, &call.location);
                }

                // Gate env/file behind --allow-env
                if !self.allow_env && (func_name == "env" || func_name == "file") {
                    let help = if func_name == "env" {
                        "env() reads environment variables, making output non-deterministic\n  = in CI/CD, prefer: --set key=\"$VALUE\"\n  = for local development: hone compile --allow-env <file>".to_string()
                    } else {
                        "file() reads external files, making output non-deterministic\n  = for local development: hone compile --allow-env <file>".to_string()
                    };
                    return Err(HoneError::EnvNotAllowed {
                        src: self.source.clone(),
                        span: (call.location.offset, call.location.length).into(),
                        func_name: func_name.clone(),
                        help,
                    });
                }

                // Call built-in function
                builtins::call_builtin(&func_name, args, &call.location, &self.source)
            }
        }
    }

    /// Invoke a user-defined function with lexical scoping and optional prelude statements
    fn invoke_user_function(
        &mut self,
        func_name: &str,
        user_fn: UserFunction,
        args: Vec<Value>,
        call_loc: &SourceLocation,
    ) -> HoneResult<Value> {
        if args.len() != user_fn.params.len() {
            return Err(HoneError::TypeMismatch {
                src: self.source.clone(),
                span: (call_loc.offset, call_loc.length).into(),
                expected: format!("{} argument(s) for fn {}", user_fn.params.len(), func_name),
                found: format!("{} argument(s)", args.len()),
                help: format!(
                    "fn {}({}) takes exactly {} argument(s)",
                    func_name,
                    user_fn.params.join(", "),
                    user_fn.params.len()
                ),
            });
        }

        // Save caller state and set up the function's lexical environment
        let saved_scopes;
        let saved_user_fns;
        let saved_mod_fns;
        let saved_source;
        let saved_preamble_len;

        if let Some(ref env) = user_fn.env {
            saved_scopes = Some(std::mem::replace(
                &mut self.scopes,
                ScopeStack::from_captured(&env.vars, &env.imports),
            ));
            saved_user_fns = Some(std::mem::replace(&mut self.user_functions, env.fns.clone()));
            saved_mod_fns = Some(std::mem::replace(
                &mut self.module_functions,
                env.module_fns.clone(),
            ));
            saved_source = Some(std::mem::replace(&mut self.source, env.source.clone()));
            saved_preamble_len = std::mem::replace(&mut self.preamble_scopes_len, 1);
        } else if self.scopes.len() > self.preamble_scopes_len {
            // Isolate local function from dynamic block/for scopes in the same file
            let lex_scopes = self.scopes.prefix_clone(self.preamble_scopes_len);
            saved_scopes = Some(std::mem::replace(&mut self.scopes, lex_scopes));
            saved_user_fns = None;
            saved_mod_fns = None;
            saved_source = None;
            saved_preamble_len = self.preamble_scopes_len;
        } else {
            saved_scopes = None;
            saved_user_fns = None;
            saved_mod_fns = None;
            saved_source = None;
            saved_preamble_len = self.preamble_scopes_len;
        }

        self.scopes.push();
        for (param, arg) in user_fn.params.iter().zip(args.iter()) {
            self.scopes.define(param, arg.clone());
        }

        let result = (|| -> HoneResult<Value> {
            let mut dummy = IndexMap::new();
            for stmt in &user_fn.prelude {
                self.eval_body_item(stmt, &mut dummy)?;
            }
            self.eval_expr(&user_fn.body)
        })();

        self.scopes.pop();
        if let Some(old_scopes) = saved_scopes {
            self.scopes = old_scopes;
        }
        if let Some(old_fns) = saved_user_fns {
            self.user_functions = old_fns;
        }
        if let Some(old_mod_fns) = saved_mod_fns {
            self.module_functions = old_mod_fns;
        }
        if let Some(old_source) = saved_source {
            self.source = old_source;
        }
        self.preamble_scopes_len = saved_preamble_len;

        result
    }

    /// Evaluate a field access expression (`base.field` or `base?.field`)
    fn eval_field_access(&mut self, fa: &FieldAccessExpr) -> HoneResult<Value> {
        let base = self.eval_expr(&fa.base)?;
        match base {
            Value::Null if fa.optional => Ok(Value::Null),
            Value::Object(ref obj) => Ok(obj.get(&fa.field).cloned().unwrap_or(Value::Null)),
            other => Err(HoneError::TypeMismatch {
                src: self.source.clone(),
                span: (fa.location.offset, fa.location.length).into(),
                expected: if fa.optional {
                    "object or null".to_string()
                } else {
                    "object".to_string()
                },
                found: other.type_name().to_string(),
                help: format!(
                    "cannot access {}{} on {}",
                    if fa.optional { "?." } else { "." },
                    fa.field,
                    other.type_name()
                ),
            }),
        }
    }

    /// Evaluate an index expression
    fn eval_index(&mut self, idx: &IndexExpr) -> HoneResult<Value> {
        let base = self.eval_expr(&idx.base)?;
        let index = self.eval_expr(&idx.index)?;

        match (&base, &index) {
            (Value::Array(arr), Value::Int(i)) => {
                let i = *i as usize;
                if i < arr.len() {
                    Ok(arr[i].clone())
                } else {
                    Err(HoneError::TypeMismatch {
                        src: self.source.clone(),
                        span: (idx.location.offset, idx.location.length).into(),
                        expected: format!("index < {}", arr.len()),
                        found: i.to_string(),
                        help: "array index out of bounds".to_string(),
                    })
                }
            }
            (Value::Object(obj), Value::String(key)) => {
                Ok(obj.get(key).cloned().unwrap_or(Value::Null))
            }
            _ => Err(HoneError::TypeMismatch {
                src: self.source.clone(),
                span: (idx.location.offset, idx.location.length).into(),
                expected: "array[int] or object[string]".to_string(),
                found: format!("{}[{}]", base.type_name(), index.type_name()),
                help: "invalid indexing".to_string(),
            }),
        }
    }

    /// Evaluate a conditional expression
    fn eval_conditional(&mut self, cond: &ConditionalExpr) -> HoneResult<Value> {
        let condition = self.eval_expr(&cond.condition)?;

        if condition.is_truthy() {
            self.eval_expr(&cond.then_branch)
        } else {
            self.eval_expr(&cond.else_branch)
        }
    }

    /// Define a variable in the current scope (for external use)
    pub fn define(&mut self, name: impl Into<String>, value: Value) {
        self.scopes.define(name, value);
    }

    /// Add an import to the current scope
    pub fn add_import(&mut self, alias: impl Into<String>, value: Value) {
        self.scopes.add_import(alias, value);
    }

    /// Lookup a variable in the current scope
    pub fn lookup(&self, name: &str) -> Option<Value> {
        self.scopes.get(name).cloned()
    }

    /// Get user-defined function names (for export)
    pub fn user_function_names(&self) -> Vec<String> {
        self.user_functions.keys().cloned().collect()
    }

    /// Register a user-defined function (for import, backward-compatible helper)
    pub fn register_user_function(&mut self, name: String, params: Vec<String>, body: Expr) {
        self.user_functions.insert(
            name,
            UserFunction {
                params,
                prelude: Vec::new(),
                body,
                env: None,
            },
        );
    }

    /// Register a full user-defined function with optional prelude and captured lexical env
    pub fn register_user_function_full(&mut self, name: String, func: UserFunction) {
        self.user_functions.insert(name, func);
    }

    /// Register all functions exported by a whole-imported module under `alias`
    pub fn register_module_functions(
        &mut self,
        alias: impl Into<String>,
        funcs: HashMap<String, UserFunction>,
    ) {
        if !funcs.is_empty() {
            self.module_functions.insert(alias.into(), funcs);
        }
    }

    /// Export a captured lexical environment snapshot of this module after preamble evaluation
    pub fn export_captured_env(&self) -> CapturedEnv {
        let (vars, imports) = self.scopes.snapshot_flat();
        CapturedEnv {
            vars,
            imports,
            fns: self.user_functions.clone(),
            module_fns: self.module_functions.clone(),
            source: self.source.clone(),
        }
    }

    /// Evaluate a when/else chain in body context (merges items into target object)
    fn eval_when_body(
        &mut self,
        when: &WhenBlock,
        target: &mut IndexMap<String, Value>,
    ) -> HoneResult<()> {
        let condition = self.eval_expr(&when.condition)?;
        if condition.is_truthy() {
            for item in &when.body {
                self.eval_body_item(item, target)?;
            }
        } else if let Some(ref else_branch) = when.else_branch {
            match else_branch {
                ElseBranch::ElseWhen(else_when) => {
                    self.eval_when_body(else_when, target)?;
                }
                ElseBranch::Else(else_body, _) => {
                    for item in else_body {
                        self.eval_body_item(item, target)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Evaluate a when/else chain in expression context (returns a Value)
    fn eval_when_expr(&mut self, when: &WhenBlock) -> HoneResult<Value> {
        let condition = self.eval_expr(&when.condition)?;
        if condition.is_truthy() {
            let mut obj = IndexMap::new();
            for item in &when.body {
                self.eval_body_item(item, &mut obj)?;
            }
            Ok(Value::Object(obj))
        } else if let Some(ref else_branch) = when.else_branch {
            match else_branch {
                ElseBranch::ElseWhen(else_when) => self.eval_when_expr(else_when),
                ElseBranch::Else(else_body, _) => {
                    let mut obj = IndexMap::new();
                    for item in else_body {
                        self.eval_body_item(item, &mut obj)?;
                    }
                    Ok(Value::Object(obj))
                }
            }
        } else {
            Ok(Value::Null)
        }
    }

    /// Evaluate a when/else chain in array context (pushes elements into result)
    fn eval_when_array(&mut self, when: &WhenBlock, result: &mut Vec<Value>) -> HoneResult<()> {
        let condition = self.eval_expr(&when.condition)?;
        if condition.is_truthy() {
            for item in &when.body {
                if let BodyItem::KeyValue(kv) = item {
                    result.push(self.eval_expr(&kv.value)?);
                }
            }
        } else if let Some(ref else_branch) = when.else_branch {
            match else_branch {
                ElseBranch::ElseWhen(else_when) => {
                    self.eval_when_array(else_when, result)?;
                }
                ElseBranch::Else(else_body, _) => {
                    for item in else_body {
                        if let BodyItem::KeyValue(kv) = item {
                            result.push(self.eval_expr(&kv.value)?);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Try to resolve a variable name (possibly dotted) to a display string.
    /// Used for assertion error context. Returns None if not resolvable.
    fn try_resolve_display_value(&self, name: &str) -> Option<String> {
        let parts: Vec<&str> = name.split('.').collect();
        let root = self.scopes.get(parts[0])?;

        let mut value = root.clone();
        for part in &parts[1..] {
            match value {
                Value::Object(ref obj) => {
                    value = obj.get(*part)?.clone();
                }
                _ => return None,
            }
        }

        Some(match &value {
            Value::Null => "null".to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Int(n) => n.to_string(),
            Value::Float(f) => f.to_string(),
            Value::String(s) => format!("\"{}\"", s),
            Value::Array(arr) => format!("[...] (length {})", arr.len()),
            Value::Object(obj) => format!("{{...}} ({} keys)", obj.len()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::Parser;

    fn eval(source: &str) -> HoneResult<Value> {
        let mut lexer = Lexer::new(source, None);
        let tokens = lexer.tokenize()?;
        let mut parser = Parser::new(tokens, source, None);
        let ast = parser.parse()?;
        let mut evaluator = Evaluator::new(source);
        evaluator.evaluate(&ast)
    }

    #[test]
    fn test_simple_key_value() {
        let result = eval("name: \"hello\"").unwrap();
        assert_eq!(
            result.get_path(&["name"]),
            Some(&Value::String("hello".into()))
        );
    }

    #[test]
    fn test_let_binding() {
        let result = eval("let x = 42\nvalue: x").unwrap();
        assert_eq!(result.get_path(&["value"]), Some(&Value::Int(42)));
    }

    #[test]
    fn test_arithmetic() {
        let result = eval("x: 1 + 2 * 3").unwrap();
        assert_eq!(result.get_path(&["x"]), Some(&Value::Int(7)));
    }

    #[test]
    fn test_string_interpolation() {
        let result = eval("let name = \"world\"\nmsg: \"hello ${name}\"").unwrap();
        assert_eq!(
            result.get_path(&["msg"]),
            Some(&Value::String("hello world".into()))
        );
    }

    #[test]
    fn test_conditional_expr() {
        let result = eval("let x = true\nval: x ? 1 : 2").unwrap();
        assert_eq!(result.get_path(&["val"]), Some(&Value::Int(1)));
    }

    #[test]
    fn test_when_block() {
        let result = eval("let env = \"prod\"\nwhen env == \"prod\" { replicas: 3 }").unwrap();
        assert_eq!(result.get_path(&["replicas"]), Some(&Value::Int(3)));
    }

    #[test]
    fn test_when_block_false() {
        let result = eval("let env = \"dev\"\nwhen env == \"prod\" { replicas: 3 }").unwrap();
        assert_eq!(result.get_path(&["replicas"]), None);
    }

    #[test]
    fn test_array_literal() {
        let result = eval("arr: [1, 2, 3]").unwrap();
        assert_eq!(
            result.get_path(&["arr"]),
            Some(&Value::Array(vec![
                Value::Int(1),
                Value::Int(2),
                Value::Int(3)
            ]))
        );
    }

    #[test]
    fn test_object_literal() {
        let result = eval("obj: { a: 1, b: 2 }").unwrap();
        if let Some(Value::Object(obj)) = result.get_path(&["obj"]) {
            assert_eq!(obj.get("a"), Some(&Value::Int(1)));
            assert_eq!(obj.get("b"), Some(&Value::Int(2)));
        } else {
            panic!("expected object");
        }
    }

    #[test]
    fn test_for_in_array() {
        let result = eval("items: [for x in [1, 2, 3] { x * 2 }]").unwrap();
        assert_eq!(
            result.get_path(&["items"]),
            Some(&Value::Array(vec![
                Value::Int(2),
                Value::Int(4),
                Value::Int(6)
            ]))
        );
    }

    #[test]
    fn test_for_with_object_body() {
        let result = eval("items: [for i in [1, 2] { name: \"item-${i}\" }]").unwrap();
        if let Some(Value::Array(arr)) = result.get_path(&["items"]) {
            assert_eq!(arr.len(), 2);
            if let Value::Object(obj) = &arr[0] {
                assert_eq!(obj.get("name"), Some(&Value::String("item-1".into())));
            }
        } else {
            panic!("expected array");
        }
    }

    #[test]
    fn test_block_syntax() {
        let result = eval("server {\n  host: \"localhost\"\n  port: 8080\n}").unwrap();
        if let Some(Value::Object(server)) = result.get_path(&["server"]) {
            assert_eq!(server.get("host"), Some(&Value::String("localhost".into())));
            assert_eq!(server.get("port"), Some(&Value::Int(8080)));
        } else {
            panic!("expected server object");
        }
    }

    #[test]
    fn test_nested_blocks() {
        let result = eval("server { config { debug: true } }").unwrap();
        assert_eq!(
            result.get_path(&["server", "config", "debug"]),
            Some(&Value::Bool(true))
        );
    }

    #[test]
    fn test_path_expression() {
        let result = eval("let cfg = { port: 8080 }\nport: cfg.port").unwrap();
        assert_eq!(result.get_path(&["port"]), Some(&Value::Int(8080)));
    }

    #[test]
    fn test_index_expression() {
        let result = eval("let arr = [1, 2, 3]\nval: arr[1]").unwrap();
        assert_eq!(result.get_path(&["val"]), Some(&Value::Int(2)));
    }

    #[test]
    fn test_builtin_len() {
        let result = eval("x: len([1, 2, 3])").unwrap();
        assert_eq!(result.get_path(&["x"]), Some(&Value::Int(3)));
    }

    #[test]
    fn test_builtin_range() {
        let result = eval("x: range(3)").unwrap();
        assert_eq!(
            result.get_path(&["x"]),
            Some(&Value::Array(vec![
                Value::Int(0),
                Value::Int(1),
                Value::Int(2)
            ]))
        );
    }

    #[test]
    fn test_unary_neg() {
        let result = eval("x: -5").unwrap();
        assert_eq!(result.get_path(&["x"]), Some(&Value::Int(-5)));
    }

    #[test]
    fn test_unary_not() {
        let result = eval("x: !true").unwrap();
        assert_eq!(result.get_path(&["x"]), Some(&Value::Bool(false)));
    }

    #[test]
    fn test_comparison() {
        let result = eval("x: 5 > 3").unwrap();
        assert_eq!(result.get_path(&["x"]), Some(&Value::Bool(true)));
    }

    #[test]
    fn test_logical_and() {
        let result = eval("x: true && false").unwrap();
        assert_eq!(result.get_path(&["x"]), Some(&Value::Bool(false)));
    }

    #[test]
    fn test_logical_or() {
        let result = eval("x: true || false").unwrap();
        assert_eq!(result.get_path(&["x"]), Some(&Value::Bool(true)));
    }

    #[test]
    fn test_null_coalesce() {
        let result = eval("x: null ?? 42").unwrap();
        assert_eq!(result.get_path(&["x"]), Some(&Value::Int(42)));
    }

    #[test]
    fn test_spread_in_array() {
        let result = eval("let a = [1, 2]\narr: [...a, 3]").unwrap();
        assert_eq!(
            result.get_path(&["arr"]),
            Some(&Value::Array(vec![
                Value::Int(1),
                Value::Int(2),
                Value::Int(3)
            ]))
        );
    }

    #[test]
    fn test_spread_in_object() {
        let result = eval("let base = { a: 1 }\nobj: { ...base, b: 2 }").unwrap();
        if let Some(Value::Object(obj)) = result.get_path(&["obj"]) {
            assert_eq!(obj.get("a"), Some(&Value::Int(1)));
            assert_eq!(obj.get("b"), Some(&Value::Int(2)));
        } else {
            panic!("expected object");
        }
    }

    #[test]
    fn test_undefined_variable_error() {
        let result = eval("x: undefined_var");
        assert!(result.is_err());
    }

    #[test]
    fn test_type_error_on_add() {
        let result = eval("x: 1 + \"hello\"");
        assert!(result.is_err());
    }

    #[test]
    fn test_assert_pass() {
        let result = eval("let x = 5\nassert x > 0\nval: x");
        assert!(result.is_ok());
    }

    #[test]
    fn test_assert_fail() {
        let result = eval("let x = 0\nassert x > 0: \"x must be positive\"");
        assert!(result.is_err());
        if let Err(HoneError::AssertionFailed { message, .. }) = result {
            assert_eq!(message, "x must be positive");
        }
    }

    #[test]
    fn test_complete_example() {
        let source = r#"
let env = "production"
let base_port = 8000

server {
  host: "localhost"
  port: base_port + 1
  name: "api-${env}"
  ssl: true
}

ports: [80, 443, 8080]

when env == "production" {
  replicas: 3
}

containers: [
  for i in [1, 2, 3] {
    name: "worker-${i}"
  }
]
"#;
        let result = eval(source).unwrap();

        assert_eq!(
            result.get_path(&["server", "host"]),
            Some(&Value::String("localhost".into()))
        );
        assert_eq!(
            result.get_path(&["server", "port"]),
            Some(&Value::Int(8001))
        );
        assert_eq!(
            result.get_path(&["server", "name"]),
            Some(&Value::String("api-production".into()))
        );
        assert_eq!(result.get_path(&["replicas"]), Some(&Value::Int(3)));

        if let Some(Value::Array(containers)) = result.get_path(&["containers"]) {
            assert_eq!(containers.len(), 3);
        } else {
            panic!("expected containers array");
        }
    }

    #[test]
    fn test_deep_merge_objects() {
        // Test that objects with same key get deep merged
        let source = r#"
server {
  host: "localhost"
  port: 8080
}
server {
  port: 9000
  debug: true
}
"#;
        let result = eval(source).unwrap();
        if let Some(Value::Object(server)) = result.get_path(&["server"]) {
            assert_eq!(server.get("host"), Some(&Value::String("localhost".into())));
            assert_eq!(server.get("port"), Some(&Value::Int(9000))); // Second wins
            assert_eq!(server.get("debug"), Some(&Value::Bool(true)));
        } else {
            panic!("expected server object");
        }
    }

    #[test]
    fn test_append_operator_arrays() {
        let source = r#"
items: [1, 2]
items +: [3, 4]
"#;
        let result = eval(source).unwrap();
        if let Some(Value::Array(items)) = result.get_path(&["items"]) {
            assert_eq!(items.len(), 4);
            assert_eq!(items[0], Value::Int(1));
            assert_eq!(items[1], Value::Int(2));
            assert_eq!(items[2], Value::Int(3));
            assert_eq!(items[3], Value::Int(4));
        } else {
            panic!("expected items array");
        }
    }

    #[test]
    fn test_append_operator_objects() {
        let source = r#"
config: { a: 1 }
config +: { b: 2 }
"#;
        let result = eval(source).unwrap();
        if let Some(Value::Object(config)) = result.get_path(&["config"]) {
            assert_eq!(config.get("a"), Some(&Value::Int(1)));
            assert_eq!(config.get("b"), Some(&Value::Int(2)));
        } else {
            panic!("expected config object");
        }
    }

    #[test]
    fn test_replace_operator() {
        let source = r#"
server: { host: "old", port: 8080 }
server !: { name: "new" }
"#;
        let result = eval(source).unwrap();
        if let Some(Value::Object(server)) = result.get_path(&["server"]) {
            // Replace completely ignores previous value
            assert_eq!(server.get("host"), None);
            assert_eq!(server.get("port"), None);
            assert_eq!(server.get("name"), Some(&Value::String("new".into())));
        } else {
            panic!("expected server object");
        }
    }

    #[test]
    fn test_nested_deep_merge() {
        let source = r#"
config {
  server {
    host: "localhost"
  }
}
config {
  server {
    port: 8080
  }
  client {
    timeout: 30
  }
}
"#;
        let result = eval(source).unwrap();
        assert_eq!(
            result.get_path(&["config", "server", "host"]),
            Some(&Value::String("localhost".into()))
        );
        assert_eq!(
            result.get_path(&["config", "server", "port"]),
            Some(&Value::Int(8080))
        );
        assert_eq!(
            result.get_path(&["config", "client", "timeout"]),
            Some(&Value::Int(30))
        );
    }

    #[test]
    fn test_append_type_mismatch_error() {
        // Append requires compatible types
        let result = eval("x: 1\nx +: [2]");
        assert!(result.is_err());
    }

    // ── Location map tests ───────────────────────────────────────────────

    fn eval_with_locations(source: &str) -> HoneResult<(Value, LocationMap)> {
        let mut lexer = Lexer::new(source, None);
        let tokens = lexer.tokenize()?;
        let mut parser = Parser::new(tokens, source, None);
        let ast = parser.parse()?;
        let mut evaluator = Evaluator::new(source);
        let value = evaluator.evaluate(&ast)?;
        Ok((value, evaluator.location_map().clone()))
    }

    #[test]
    fn test_location_map_key_values() {
        let source = "name: \"hello\"\nport: 8080";
        let (_value, locations) = eval_with_locations(source).unwrap();
        assert!(locations.contains_key("name"), "should record 'name' path");
        assert!(locations.contains_key("port"), "should record 'port' path");
        assert_eq!(locations["name"].line, 1);
        assert_eq!(locations["port"].line, 2);
    }

    #[test]
    fn test_location_map_blocks() {
        let source = "server {\n  host: \"localhost\"\n  port: 8080\n}";
        let (_value, locations) = eval_with_locations(source).unwrap();
        assert!(locations.contains_key("server"), "should record block path");
        assert!(
            locations.contains_key("server.host"),
            "should record nested key"
        );
        assert!(
            locations.contains_key("server.port"),
            "should record nested key"
        );
        assert_eq!(locations["server"].line, 1);
        assert_eq!(locations["server.host"].line, 2);
        assert_eq!(locations["server.port"].line, 3);
    }

    #[test]
    fn test_location_map_spread() {
        let source = "let base = { a: 1, b: 2 }\n...base";
        let (_value, locations) = eval_with_locations(source).unwrap();
        assert!(locations.contains_key("a"), "should record spread key 'a'");
        assert!(locations.contains_key("b"), "should record spread key 'b'");
    }

    #[test]
    fn test_location_map_when_block() {
        let source = "let x = true\nwhen x {\n  enabled: true\n}";
        let (_value, locations) = eval_with_locations(source).unwrap();
        assert!(
            locations.contains_key("enabled"),
            "should record key inside when block"
        );
    }

    #[test]
    fn test_location_map_deeply_nested() {
        let source = "a {\n  b {\n    c: 42\n  }\n}";
        let (_value, locations) = eval_with_locations(source).unwrap();
        assert!(locations.contains_key("a"));
        assert!(locations.contains_key("a.b"));
        assert!(locations.contains_key("a.b.c"));
        assert_eq!(locations["a.b.c"].line, 3);
    }

    // --- Group 1: env/file allow_env and recursion tests ---

    fn eval_with_env(source: &str) -> HoneResult<Value> {
        let mut lexer = Lexer::new(source, None);
        let tokens = lexer.tokenize()?;
        let mut parser = Parser::new(tokens, source, None);
        let ast = parser.parse()?;
        let mut evaluator = Evaluator::new(source);
        evaluator.set_allow_env(true);
        evaluator.evaluate(&ast)
    }

    #[test]
    fn test_env_requires_allow_env() {
        let result = eval(r#"val: env("PATH")"#);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, HoneError::EnvNotAllowed { .. }));
    }

    #[test]
    fn test_file_requires_allow_env() {
        let result = eval(r#"val: file("nonexistent.txt")"#);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, HoneError::EnvNotAllowed { .. }));
    }

    #[test]
    fn test_env_works_when_allowed() {
        let result = eval_with_env(r#"val: env("PATH")"#);
        assert!(
            result.is_ok(),
            "env() should work with allow_env: {:?}",
            result.err()
        );
        if let Some(Value::String(s)) = result.unwrap().get_path(&["val"]) {
            assert!(!s.is_empty(), "PATH should be non-empty");
        } else {
            panic!("expected string value for PATH");
        }
    }

    #[test]
    fn test_recursion_limit_exceeded() {
        // Directly test the depth check by pre-setting depth near the limit
        // and evaluating a simple expression
        use crate::lexer::token::SourceLocation;
        use crate::parser::ast::Expr;

        let source = "test";
        let mut evaluator = Evaluator::new(source);
        // Set depth to just below MAX_EVAL_DEPTH
        evaluator.depth = MAX_EVAL_DEPTH;

        let loc = SourceLocation::new(None, 1, 1, 0, 4);
        let simple_expr = Expr::Integer(1, loc);
        let result = evaluator.eval_expr(&simple_expr);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, HoneError::RecursionLimitExceeded { .. }),
            "expected RecursionLimitExceeded, got: {:?}",
            err
        );
    }

    #[test]
    fn test_for_at_top_level_is_valid() {
        // for at body level generates key-value pairs into the output object
        let result = eval(r#"for x in [1, 2] { "k${x}": x }"#);
        assert!(
            result.is_ok(),
            "for at body level should be valid: {:?}",
            result.err()
        );
        let val = result.unwrap();
        assert_eq!(val.get_path(&["k1"]), Some(&Value::Int(1)));
        assert_eq!(val.get_path(&["k2"]), Some(&Value::Int(2)));
    }

    // --- Group 3: String Interpolation Edge Cases ---

    #[test]
    fn test_interpolation_null_renders_as_null_string() {
        let result = eval("let x = null\nval: \"prefix-${x}\"").unwrap();
        assert_eq!(
            result.get_path(&["val"]),
            Some(&Value::String("prefix-null".into()))
        );
    }

    #[test]
    fn test_interpolation_array_uses_display() {
        let result = eval("let arr = [1, 2, 3]\nval: \"items: ${arr}\"").unwrap();
        assert_eq!(
            result.get_path(&["val"]),
            Some(&Value::String("items: [1, 2, 3]".into()))
        );
    }

    #[test]
    fn test_interpolation_object_uses_display() {
        let result = eval("let obj = { a: 1 }\nval: \"data: ${obj}\"").unwrap();
        assert_eq!(
            result.get_path(&["val"]),
            Some(&Value::String("data: {a: 1}".into()))
        );
    }

    #[test]
    fn test_interpolation_bool_renders() {
        let result = eval("let b = true\nval: \"flag: ${b}\"").unwrap();
        assert_eq!(
            result.get_path(&["val"]),
            Some(&Value::String("flag: true".into()))
        );
    }

    #[test]
    fn test_interpolation_float_trailing_dot_zero() {
        let result = eval("let f = 2.0\nval: \"${f}\"").unwrap();
        assert_eq!(
            result.get_path(&["val"]),
            Some(&Value::String("2.0".into()))
        );
    }

    // --- Group 4: Arithmetic & Numeric Edge Cases ---

    #[test]
    fn test_null_arithmetic_type_mismatch() {
        let result = eval("let x = null\nval: x + 1");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, HoneError::TypeMismatch { .. }));
    }

    #[test]
    fn test_float_overflow_produces_infinity() {
        let result = eval("val: 1.0e308 * 10.0").unwrap();
        match result.get_path(&["val"]) {
            Some(Value::Float(f)) => assert!(f.is_infinite(), "expected infinity, got {}", f),
            other => panic!("expected Float, got {:?}", other),
        }
    }

    #[test]
    fn test_int_float_mixed_comparison() {
        let result = eval("a: 1 < 2.0\nb: 1.0 == 1").unwrap();
        assert_eq!(result.get_path(&["a"]), Some(&Value::Bool(true)));
        assert_eq!(result.get_path(&["b"]), Some(&Value::Bool(true)));
    }

    #[test]
    fn test_comparison_bool_vs_int_errors() {
        let result = eval("val: true < 2");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, HoneError::TypeMismatch { .. }));
    }

    #[test]
    fn test_integer_overflow_subtraction() {
        // i64::MIN is -9223372036854775808, subtracting 1 should overflow
        let result = eval("val: (-9223372036854775807 - 1) - 1");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, HoneError::ArithmeticOverflow { .. }),
            "expected ArithmeticOverflow, got: {:?}",
            err
        );
    }

    #[test]
    fn test_ternary_right_associativity() {
        // false ? 1 : true ? 2 : 3  should parse as  false ? 1 : (true ? 2 : 3) = 2
        let result = eval("val: false ? 1 : true ? 2 : 3").unwrap();
        assert_eq!(result.get_path(&["val"]), Some(&Value::Int(2)));
    }

    #[test]
    fn test_comparison_chaining_is_error() {
        // 1 < 2 evaluates to true, then true < 3 is a type error
        let result = eval("val: 1 < 2 < 3");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, HoneError::TypeMismatch { .. }));
    }

    // --- Group 5: Collection & Indexing Edge Cases ---

    #[test]
    fn test_for_loop_empty_array() {
        let result = eval("val: for x in [] { x }").unwrap();
        assert_eq!(result.get_path(&["val"]), Some(&Value::Array(vec![])));
    }

    #[test]
    fn test_for_loop_empty_object() {
        let result = eval("val: for (k, v) in {} { k }").unwrap();
        assert_eq!(result.get_path(&["val"]), Some(&Value::Array(vec![])));
    }

    #[test]
    fn test_array_index_out_of_bounds() {
        let result = eval("let arr = [10, 20]\nval: arr[5]");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, HoneError::TypeMismatch { .. }));
    }

    #[test]
    fn test_missing_object_key_returns_null() {
        let result = eval("let obj = { a: 1 }\nval: obj.nonexistent").unwrap();
        assert_eq!(result.get_path(&["val"]), Some(&Value::Null));
    }

    #[test]
    fn test_spread_empty_object() {
        let result = eval("let empty = {}\n...empty\na: 1").unwrap();
        assert_eq!(result.get_path(&["a"]), Some(&Value::Int(1)));
    }

    #[test]
    fn test_nested_for_in_expression() {
        // Nested for in array expression position produces array of arrays
        let source = r#"
let inner = for j in [10, 20] { j * 2 }
val: for i in [1, 2] {
    i + inner[0]
}
"#;
        let result = eval(source).unwrap();
        if let Some(Value::Array(arr)) = result.get_path(&["val"]) {
            assert_eq!(arr.len(), 2);
            assert_eq!(arr[0], Value::Int(21)); // 1 + 20
            assert_eq!(arr[1], Value::Int(22)); // 2 + 20
        } else {
            panic!("expected array");
        }
    }

    #[test]
    fn test_empty_object_is_falsy() {
        let result = eval("let x = {}\nwhen x {\n  a: 1\n}").unwrap();
        // When condition is falsy (empty object), body should not execute
        assert_eq!(result.get_path(&["a"]), None);
    }

    #[test]
    fn test_empty_array_is_falsy() {
        let result = eval("let x = []\nwhen x {\n  a: 1\n}").unwrap();
        assert_eq!(result.get_path(&["a"]), None);
    }

    // --- Group 6: Merge & Override Behaviors ---

    #[test]
    fn test_array_merge_replaces_not_concatenates() {
        let result = eval("items: [1, 2]\nitems: [3, 4]").unwrap();
        assert_eq!(
            result.get_path(&["items"]),
            Some(&Value::Array(vec![Value::Int(3), Value::Int(4)]))
        );
    }

    #[test]
    fn test_deep_merge_type_mismatch_overlay_wins() {
        // When a key has an object then gets a scalar, scalar wins
        let result =
            eval("config {\n  server {\n    port: 80\n  }\n}\nconfig {\n  server: \"replaced\"\n}")
                .unwrap();
        assert_eq!(
            result.get_path(&["config", "server"]),
            Some(&Value::String("replaced".into()))
        );
    }

    #[test]
    fn test_append_operator_to_array() {
        let result = eval("items: [1, 2]\nitems +: [3, 4]").unwrap();
        assert_eq!(
            result.get_path(&["items"]),
            Some(&Value::Array(vec![
                Value::Int(1),
                Value::Int(2),
                Value::Int(3),
                Value::Int(4)
            ]))
        );
    }

    #[test]
    fn test_function_param_shadows_outer() {
        let source = r#"
fn double(x) { x * 2 }
let x = 100
a: double(5)
b: x
"#;
        let result = eval(source).unwrap();
        assert_eq!(result.get_path(&["a"]), Some(&Value::Int(10)));
        assert_eq!(result.get_path(&["b"]), Some(&Value::Int(100)));
    }

    #[test]
    fn test_when_no_match_produces_no_keys() {
        let result = eval("when false {\n  x: 1\n  y: 2\n}").unwrap();
        assert_eq!(result.get_path(&["x"]), None);
        assert_eq!(result.get_path(&["y"]), None);
    }
}
