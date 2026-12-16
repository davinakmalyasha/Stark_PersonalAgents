//! TypeScript type stripping for plugin sources.
//!
//! Parses with `oxc_parser` (TS mode) and splices the original
//! text: type annotations, interfaces/type aliases, generics,
//! `as`/`satisfies`/non-null unwraps, type-only imports/exports,
//! `implements` clauses, and textual modifier keywords are
//! deleted; the result is re-parsed as plain JS and rejected
//! when it does not parse (exotic syntax such as enums,
//! namespaces, parameter properties, and decorators fails with a
//! clear unsupported-syntax error instead of a corrupt rewrite).

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType, Span};

#[derive(Clone, Copy, Debug)]
enum Edit {
    Delete {
        start: u32,
        end: u32,
    },
    Unwrap {
        start: u32,
        end: u32,
        inner_start: u32,
        inner_end: u32,
    },
}

impl Edit {
    fn range(&self) -> (u32, u32) {
        match *self {
            Edit::Delete { start, end } => (start, end),
            Edit::Unwrap { start, end, .. } => (start, end),
        }
    }
}

struct Stripper<'a> {
    src: &'a str,
    edits: Vec<Edit>,
    error: Option<String>,
}

const MODIFIER_KEYWORDS: &[&str] = &[
    "private",
    "protected",
    "public",
    "readonly",
    "override",
    "abstract",
    "declare",
];

impl<'a> Stripper<'a> {
    fn delete(&mut self, span: Span) {
        self.edits.push(Edit::Delete {
            start: span.start,
            end: span.end,
        });
    }

    fn delete_range(&mut self, start: u32, end: u32) {
        if start < end {
            self.edits.push(Edit::Delete { start, end });
        }
    }

    fn unwrap(&mut self, span: Span, inner: Span) {
        self.edits.push(Edit::Unwrap {
            start: span.start,
            end: span.end,
            inner_start: inner.start,
            inner_end: inner.end,
        });
    }

    fn fail(&mut self, message: &str) {
        if self.error.is_none() {
            self.error = Some(message.to_string());
        }
    }

    /// Deletes modifier keywords occurring in `src[from..to]`
    /// (word-boundary scan; the slice is a modifier zone with no
    /// string literals).
    fn strip_keywords(&mut self, from: u32, to: u32) {
        let slice = &self.src[from as usize..to as usize];
        let bytes = slice.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let ch = bytes[i] as char;
            if ch.is_ascii_alphabetic() || ch == '_' {
                let start = i;
                while i < bytes.len()
                    && ((bytes[i] as char).is_ascii_alphanumeric() || bytes[i] == b'_')
                {
                    i += 1;
                }
                let word = &slice[start..i];
                if MODIFIER_KEYWORDS.contains(&word) {
                    let mut end = i;
                    while end < bytes.len() && bytes[end] == b' ' {
                        end += 1;
                    }
                    self.delete_range(from + start as u32, from + end as u32);
                }
            } else {
                i += 1;
            }
        }
    }

    fn walk_program(&mut self, program: &Program) {
        for stmt in &program.body {
            self.walk_statement(stmt);
        }
    }

    fn walk_statement(&mut self, stmt: &Statement) {
        match stmt {
            Statement::BlockStatement(block) => self.walk_statements(&block.body),
            Statement::BreakStatement(_)
            | Statement::ContinueStatement(_)
            | Statement::DebuggerStatement(_)
            | Statement::EmptyStatement(_) => {}
            Statement::DoWhileStatement(node) => {
                self.walk_statement(&node.body);
                self.walk_expression(&node.test);
            }
            Statement::ExpressionStatement(node) => self.walk_expression(&node.expression),
            Statement::ForInStatement(node) => {
                self.walk_for_left(&node.left);
                self.walk_expression(&node.right);
                self.walk_statement(&node.body);
            }
            Statement::ForOfStatement(node) => {
                self.walk_for_left(&node.left);
                self.walk_expression(&node.right);
                self.walk_statement(&node.body);
            }
            Statement::ForStatement(node) => {
                if let Some(init) = &node.init {
                    self.walk_for_init(init);
                }
                if let Some(test) = &node.test {
                    self.walk_expression(test);
                }
                if let Some(update) = &node.update {
                    self.walk_expression(update);
                }
                self.walk_statement(&node.body);
            }
            Statement::IfStatement(node) => {
                self.walk_expression(&node.test);
                self.walk_statement(&node.consequent);
                if let Some(alternate) = &node.alternate {
                    self.walk_statement(alternate);
                }
            }
            Statement::LabeledStatement(node) => self.walk_statement(&node.body),
            Statement::ReturnStatement(node) => {
                if let Some(argument) = &node.argument {
                    self.walk_expression(argument);
                }
            }
            Statement::SwitchStatement(node) => {
                self.walk_expression(&node.discriminant);
                for case in &node.cases {
                    if let Some(test) = &case.test {
                        self.walk_expression(test);
                    }
                    self.walk_statements(&case.consequent);
                }
            }
            Statement::ThrowStatement(node) => self.walk_expression(&node.argument),
            Statement::TryStatement(node) => {
                self.walk_statements(&node.block.body);
                if let Some(handler) = &node.handler {
                    if let Some(param) = &handler.param {
                        self.walk_pattern(&param.pattern);
                    }
                    self.walk_statements(&handler.body.body);
                }
                if let Some(finalizer) = &node.finalizer {
                    self.walk_statements(&finalizer.body);
                }
            }
            Statement::WhileStatement(node) => {
                self.walk_expression(&node.test);
                self.walk_statement(&node.body);
            }
            Statement::WithStatement(node) => {
                self.walk_expression(&node.object);
                self.walk_statement(&node.body);
            }
            Statement::VariableDeclaration(node) => self.walk_variable_declaration(node),
            Statement::FunctionDeclaration(node) => {
                if node.declare {
                    self.delete(node.span);
                } else {
                    self.walk_function(node);
                }
            }
            Statement::ClassDeclaration(node) => {
                if node.declare {
                    self.delete(node.span);
                } else {
                    self.walk_class(node);
                }
            }
            Statement::TSTypeAliasDeclaration(node) => self.delete(node.span),
            Statement::TSInterfaceDeclaration(node) => self.delete(node.span),
            Statement::TSEnumDeclaration(_)
            | Statement::TSModuleDeclaration(_)
            | Statement::TSGlobalDeclaration(_)
            | Statement::TSImportEqualsDeclaration(_) => {
                self.fail("TypeScript enums, namespaces, and import-equals are not supported by the plugin host");
            }
            Statement::ImportDeclaration(node) => self.walk_import_declaration(node),
            Statement::ExportNamedDeclaration(node) => self.walk_export_named(node),
            Statement::ExportAllDeclaration(node) => {
                if node.export_kind == ImportOrExportKind::Type {
                    self.delete(node.span);
                }
            }
            Statement::ExportDefaultDeclaration(node) => match &node.declaration {
                ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
                    self.walk_function(function)
                }
                ExportDefaultDeclarationKind::ClassDeclaration(class) => self.walk_class(class),
                kind => {
                    if let Some(expression) = kind.as_expression() {
                        self.walk_expression(expression);
                    }
                }
            },
            Statement::TSNamespaceExportDeclaration(node) => self.delete(node.span),
            Statement::TSExportAssignment(_) => {
                self.fail("TypeScript `export =` syntax is not supported by the plugin host");
            }
        }
    }

    fn walk_statements(&mut self, body: &[Statement]) {
        for stmt in body {
            self.walk_statement(stmt);
        }
    }

    fn walk_for_init(&mut self, init: &ForStatementInit) {
        match init {
            ForStatementInit::VariableDeclaration(declaration) => {
                self.walk_variable_declaration(declaration)
            }
            _ => {
                if let Some(expression) = init.as_expression() {
                    self.walk_expression(expression);
                }
            }
        }
    }

    fn walk_for_left(&mut self, left: &ForStatementLeft) {
        if let ForStatementLeft::VariableDeclaration(declaration) = left {
            self.walk_variable_declaration(declaration);
        }
    }

    fn walk_import_declaration(&mut self, node: &ImportDeclaration) {
        if node.import_kind == ImportOrExportKind::Type {
            self.delete(node.span);
            return;
        }
        if let Some(specifiers) = &node.specifiers {
            for specifier in specifiers {
                if let ImportDeclarationSpecifier::ImportSpecifier(specifier) = specifier
                    && specifier.import_kind == ImportOrExportKind::Type
                {
                    self.delete_specifier_in_list(specifier.span);
                }
            }
        }
    }

    fn walk_export_named(&mut self, node: &ExportNamedDeclaration) {
        if node.export_kind == ImportOrExportKind::Type {
            self.delete(node.span);
            return;
        }
        if let Some(declaration) = &node.declaration {
            // Exported declare/overload declarations erase whole
            // (deleting only the inner declaration would strand
            // the `export` keyword).
            let erased = match declaration {
                Declaration::FunctionDeclaration(function) => {
                    function.declare || function.body.is_none()
                }
                Declaration::ClassDeclaration(class) => class.declare,
                Declaration::VariableDeclaration(var) => var.declare,
                _ => false,
            };
            if erased {
                self.delete(node.span);
                return;
            }
            self.walk_declaration(declaration);
        }
        for specifier in &node.specifiers {
            if specifier.export_kind == ImportOrExportKind::Type {
                self.delete_specifier_in_list(specifier.span);
            }
        }
    }

    /// Deletes one import/export specifier plus a following comma
    /// when present (a trailing comma before `}` stays valid).
    fn delete_specifier_in_list(&mut self, span: Span) {
        let mut end = span.end;
        let bytes = self.src.as_bytes();
        let mut probe = end as usize;
        while probe < bytes.len() && (bytes[probe] == b' ' || bytes[probe] == b'\t') {
            probe += 1;
        }
        if probe < bytes.len() && bytes[probe] == b',' {
            end = probe as u32 + 1;
        }
        self.delete_range(span.start, end);
    }

    fn walk_declaration(&mut self, declaration: &Declaration) {
        match declaration {
            Declaration::VariableDeclaration(node) => self.walk_variable_declaration(node),
            Declaration::FunctionDeclaration(node) => {
                if node.declare {
                    self.delete(node.span);
                } else {
                    self.walk_function(node);
                }
            }
            Declaration::ClassDeclaration(node) => {
                if node.declare {
                    self.delete(node.span);
                } else {
                    self.walk_class(node);
                }
            }
            Declaration::TSTypeAliasDeclaration(node) => self.delete(node.span),
            Declaration::TSInterfaceDeclaration(node) => self.delete(node.span),
            Declaration::TSEnumDeclaration(_)
            | Declaration::TSModuleDeclaration(_)
            | Declaration::TSGlobalDeclaration(_)
            | Declaration::TSImportEqualsDeclaration(_) => {
                self.fail("TypeScript enums, namespaces, and import-equals are not supported by the plugin host");
            }
        }
    }

    fn walk_variable_declaration(&mut self, node: &VariableDeclaration) {
        if node.declare {
            self.delete(node.span);
            return;
        }
        for declarator in &node.declarations {
            self.walk_pattern(&declarator.id);
            if let Some(annotation) = &declarator.type_annotation {
                let start = if declarator.definite {
                    declarator.id.span().end
                } else {
                    annotation.span.start
                };
                self.delete_range(start, annotation.span.end);
            }
            if let Some(init) = &declarator.init {
                self.walk_expression(init);
            }
        }
    }

    fn walk_function(&mut self, function: &Function) {
        if function.declare || function.body.is_none() {
            // `declare function` and body-less overload signatures
            // have no runtime form (Bun erases them).
            self.delete(function.span);
            return;
        }
        if let Some(this_param) = &function.this_param {
            self.delete_specifier_in_list(this_param.span);
        }
        if let Some(type_parameters) = &function.type_parameters {
            self.delete(type_parameters.span);
        }
        self.walk_formal_parameters(&function.params);
        if let Some(return_type) = &function.return_type {
            self.delete(return_type.span);
        }
        if let Some(body) = &function.body {
            self.walk_statements(&body.statements);
        }
    }

    fn walk_formal_parameters(&mut self, params: &FormalParameters) {
        for (index, param) in params.items.iter().enumerate() {
            if param.accessibility.is_some() || param.readonly || param.r#override {
                self.fail("TypeScript parameter properties are not supported by the plugin host");
                return;
            }
            if !param.decorators.is_empty() {
                self.fail("TypeScript decorators are not supported by the plugin host");
                return;
            }
            // TS `this` parameter: drop it plus a following comma.
            let is_this = matches!(
                &param.pattern,
                BindingPattern::BindingIdentifier(identifier)
                    if identifier.name.as_str() == "this"
            );
            if is_this {
                let _ = index;
                self.delete_specifier_in_list(param.span);
                continue;
            }
            self.walk_pattern(&param.pattern);
            self.walk_annotation(
                param.type_annotation.as_deref(),
                param.optional,
                param.pattern.span(),
            );
            if let Some(initializer) = &param.initializer {
                self.walk_expression(initializer);
            }
        }
        if let Some(rest) = &params.rest {
            self.walk_pattern(&rest.rest.argument);
            self.walk_annotation(rest.type_annotation.as_deref(), false, rest.rest.span());
        }
    }

    fn walk_annotation(
        &mut self,
        annotation: Option<&TSTypeAnnotation>,
        optional: bool,
        owner_span: Span,
    ) {
        match annotation {
            Some(annotation) => {
                let start = if optional {
                    owner_span.end
                } else {
                    annotation.span.start
                };
                self.delete_range(start, annotation.span.end);
            }
            None if optional => {
                // `name?` without annotation: delete the `?`.
                let bytes = self.src.as_bytes();
                let mut probe = owner_span.end as usize;
                while probe < bytes.len() && (bytes[probe] == b' ' || bytes[probe] == b'\t') {
                    probe += 1;
                }
                if probe < bytes.len() && bytes[probe] == b'?' {
                    self.delete_range(probe as u32, probe as u32 + 1);
                }
            }
            None => {}
        }
    }

    fn walk_pattern(&mut self, pattern: &BindingPattern) {
        match pattern {
            BindingPattern::BindingIdentifier(_) => {}
            BindingPattern::ObjectPattern(object) => {
                for property in &object.properties {
                    self.walk_pattern(&property.value);
                }
                if let Some(rest) = &object.rest {
                    self.walk_pattern(&rest.argument);
                }
            }
            BindingPattern::ArrayPattern(array) => {
                for element in array.elements.iter().flatten() {
                    self.walk_pattern(element);
                }
            }
            BindingPattern::AssignmentPattern(assignment) => {
                self.walk_pattern(&assignment.left);
                self.walk_expression(&assignment.right);
            }
        }
    }

    fn walk_class(&mut self, class: &Class) {
        if !class.decorators.is_empty() {
            self.fail("TypeScript decorators are not supported by the plugin host");
            return;
        }
        if let Some(type_parameters) = &class.type_parameters {
            self.delete(type_parameters.span);
        }
        if let Some(super_type_arguments) = &class.super_type_arguments {
            self.delete(super_type_arguments.span);
        }
        if let Some(super_class) = &class.super_class {
            self.walk_expression(super_class);
        }
        if !class.implements.is_empty() {
            let first_start = class
                .implements
                .first()
                .map(|item| item.span.start)
                .unwrap_or(class.span.end);
            let last_end = class
                .implements
                .last()
                .map(|item| item.span.end)
                .unwrap_or(class.span.end);
            let bound_start = class
                .super_class
                .as_ref()
                .map(|super_class| super_class.span().end)
                .or_else(|| class.id.as_ref().map(|id| id.span.end))
                .unwrap_or(class.span.start);
            let slice = &self.src[bound_start as usize..first_start as usize];
            if let Some(keyword_at) = slice.rfind("implements") {
                self.delete_range(bound_start + keyword_at as u32, last_end);
            }
        }
        if class.r#abstract {
            // The class span starts AT the `abstract` keyword
            // (parser start_span precedes eat_modifiers); fall
            // back to a window search for safety.
            let mut candidates: Vec<usize> = Vec::new();
            if self.src[class.span.start as usize..].starts_with("abstract") {
                candidates.push(class.span.start as usize);
            }
            let mut from = (class.span.start as usize).saturating_sub(64);
            while from < class.span.start as usize && !self.src.is_char_boundary(from) {
                from += 1;
            }
            let window = &self.src[from..class.span.start as usize];
            if let Some(at) = window.rfind("abstract") {
                candidates.push(from + at);
            }
            if let Some(start) = candidates.into_iter().min() {
                let mut end = start + "abstract".len();
                while self.src.as_bytes().get(end) == Some(&b' ') {
                    end += 1;
                }
                self.delete_range(start as u32, end as u32);
            }
        }
        let body_start = class.body.span.start;
        let mut previous_end = body_start + 1;
        for member in &class.body.body {
            self.walk_class_member(member, previous_end);
            previous_end = member.span().end;
        }
    }

    fn walk_class_member(&mut self, member: &ClassElement, previous_end: u32) {
        match member {
            ClassElement::TSIndexSignature(node) => self.delete(node.span),
            ClassElement::StaticBlock(node) => self.walk_statements(&node.body),
            ClassElement::AccessorProperty(node) => {
                if node.r#type == AccessorPropertyType::TSAbstractAccessorProperty {
                    self.delete(node.span);
                    return;
                }
                if !node.decorators.is_empty() {
                    self.fail("TypeScript decorators are not supported by the plugin host");
                    return;
                }
                self.strip_keywords(previous_end, node.key.span().start);
                self.walk_annotation(
                    node.type_annotation.as_deref(),
                    node.definite,
                    node.key.span(),
                );
                if let Some(value) = &node.value {
                    self.walk_expression(value);
                }
            }
            ClassElement::PropertyDefinition(node) => {
                if node.r#type == PropertyDefinitionType::TSAbstractPropertyDefinition
                    || node.declare
                {
                    self.delete(node.span);
                    return;
                }
                if !node.decorators.is_empty() {
                    self.fail("TypeScript decorators are not supported by the plugin host");
                    return;
                }
                self.strip_keywords(previous_end, node.key.span().start);
                self.walk_annotation(
                    node.type_annotation.as_deref(),
                    node.optional || node.definite,
                    node.key.span(),
                );
                if let Some(value) = &node.value {
                    self.walk_expression(value);
                }
            }
            ClassElement::MethodDefinition(node) => {
                if node.r#type == MethodDefinitionType::TSAbstractMethodDefinition
                    || node.value.declare
                    || node.value.body.is_none()
                {
                    self.delete(node.span);
                    return;
                }
                if !node.decorators.is_empty() {
                    self.fail("TypeScript decorators are not supported by the plugin host");
                    return;
                }
                self.strip_keywords(previous_end, node.key.span().start);
                if node.optional {
                    // `foo?()` — delete the `?` between key and `(`.
                    let from = node.key.span().end as usize;
                    let to = node.value.span.start as usize;
                    if let Some(at) = self.src[from..to].find('?') {
                        self.delete_range((from + at) as u32, (from + at + 1) as u32);
                    }
                }
                self.walk_function(&node.value);
            }
        }
    }

    fn walk_expression(&mut self, expression: &Expression) {
        match expression {
            Expression::TemplateLiteral(node) => {
                for inner in &node.expressions {
                    self.walk_expression(inner);
                }
            }
            Expression::ArrayExpression(node) => {
                for element in &node.elements {
                    self.walk_array_element(element);
                }
            }
            Expression::ArrowFunctionExpression(node) => {
                if let Some(type_parameters) = &node.type_parameters {
                    self.delete(type_parameters.span);
                }
                self.walk_formal_parameters(&node.params);
                if let Some(return_type) = &node.return_type {
                    self.delete(return_type.span);
                }
                if node.expression {
                    if let Some(Statement::ExpressionStatement(statement)) =
                        node.body.statements.first()
                    {
                        self.walk_expression(&statement.expression);
                    }
                } else {
                    self.walk_statements(&node.body.statements);
                }
            }
            Expression::AssignmentExpression(node) => {
                self.walk_assignment_target(&node.left);
                self.walk_expression(&node.right);
            }
            Expression::AwaitExpression(node) => self.walk_expression(&node.argument),
            Expression::BinaryExpression(node) => {
                self.walk_expression(&node.left);
                self.walk_expression(&node.right);
            }
            Expression::CallExpression(node) => {
                if let Some(type_arguments) = &node.type_arguments {
                    self.delete(type_arguments.span);
                }
                self.walk_expression(&node.callee);
                for argument in &node.arguments {
                    self.walk_argument(argument);
                }
            }
            Expression::ChainExpression(node) => self.walk_chain_element(&node.expression),
            Expression::ClassExpression(node) => self.walk_class(node),
            Expression::ConditionalExpression(node) => {
                self.walk_expression(&node.test);
                self.walk_expression(&node.consequent);
                self.walk_expression(&node.alternate);
            }
            Expression::FunctionExpression(node) => self.walk_function(node),
            Expression::ImportExpression(node) => {
                self.walk_expression(&node.source);
                if let Some(options) = &node.options {
                    self.walk_expression(options);
                }
            }
            Expression::LogicalExpression(node) => {
                self.walk_expression(&node.left);
                self.walk_expression(&node.right);
            }
            Expression::NewExpression(node) => {
                if let Some(type_arguments) = &node.type_arguments {
                    self.delete(type_arguments.span);
                }
                self.walk_expression(&node.callee);
                for argument in &node.arguments {
                    self.walk_argument(argument);
                }
            }
            Expression::ObjectExpression(node) => {
                for property in &node.properties {
                    match property {
                        ObjectPropertyKind::ObjectProperty(property) => {
                            if property.computed {
                                self.walk_object_key(&property.key);
                            }
                            self.walk_expression(&property.value);
                        }
                        ObjectPropertyKind::SpreadProperty(property) => {
                            self.walk_expression(&property.argument);
                        }
                    }
                }
            }
            Expression::ParenthesizedExpression(node) => self.walk_expression(&node.expression),
            Expression::SequenceExpression(node) => {
                for inner in &node.expressions {
                    self.walk_expression(inner);
                }
            }
            Expression::TaggedTemplateExpression(node) => {
                self.walk_expression(&node.tag);
                for inner in &node.quasi.expressions {
                    self.walk_expression(inner);
                }
            }
            Expression::UnaryExpression(node) => self.walk_expression(&node.argument),
            Expression::UpdateExpression(node) => {
                self.walk_simple_assignment_target(&node.argument)
            }
            Expression::YieldExpression(node) => {
                if let Some(argument) = &node.argument {
                    self.walk_expression(argument);
                }
            }
            Expression::PrivateInExpression(node) => self.walk_expression(&node.right),
            Expression::JSXElement(node) => self.walk_jsx_element(node),
            Expression::JSXFragment(node) => {
                for child in &node.children {
                    self.walk_jsx_child(child);
                }
            }
            Expression::TSAsExpression(node) => {
                self.unwrap(node.span, node.expression.span());
                self.walk_expression(&node.expression);
            }
            Expression::TSSatisfiesExpression(node) => {
                self.unwrap(node.span, node.expression.span());
                self.walk_expression(&node.expression);
            }
            Expression::TSTypeAssertion(node) => {
                self.unwrap(node.span, node.expression.span());
                self.walk_expression(&node.expression);
            }
            Expression::TSNonNullExpression(node) => {
                self.unwrap(node.span, node.expression.span());
                self.walk_expression(&node.expression);
            }
            Expression::TSInstantiationExpression(node) => {
                self.delete(node.type_arguments.span);
                self.walk_expression(&node.expression);
            }
            Expression::ComputedMemberExpression(node) => {
                self.walk_expression(&node.object);
                self.walk_expression(&node.expression);
            }
            Expression::StaticMemberExpression(node) => {
                self.walk_expression(&node.object);
            }
            Expression::PrivateFieldExpression(node) => {
                self.walk_expression(&node.object);
            }
            _ => {}
        }
    }

    fn walk_jsx_element(&mut self, node: &JSXElement) {
        for attribute in &node.opening_element.attributes {
            if let JSXAttributeItem::Attribute(attribute) = attribute
                && let Some(value) = &attribute.value
            {
                self.walk_jsx_attribute_value(value);
            }
        }
        if let Some(closing) = &node.closing_element {
            let _ = closing;
        }
        for child in &node.children {
            self.walk_jsx_child(child);
        }
    }

    fn walk_jsx_attribute_value(&mut self, value: &JSXAttributeValue) {
        if let JSXAttributeValue::ExpressionContainer(container) = value {
            self.walk_jsx_expression(&container.expression);
        }
    }

    fn walk_jsx_child(&mut self, child: &JSXChild) {
        match child {
            JSXChild::Element(element) => self.walk_jsx_element(element),
            JSXChild::Fragment(fragment) => {
                for inner in &fragment.children {
                    self.walk_jsx_child(inner);
                }
            }
            JSXChild::ExpressionContainer(container) => {
                self.walk_jsx_expression(&container.expression)
            }
            _ => {}
        }
    }

    fn walk_jsx_expression(&mut self, expression: &JSXExpression) {
        if let Some(inner) = expression.as_expression() {
            self.walk_expression(inner);
        }
    }

    fn walk_chain_element(&mut self, element: &ChainElement) {
        match element {
            ChainElement::CallExpression(node) => {
                if let Some(type_arguments) = &node.type_arguments {
                    self.delete(type_arguments.span);
                }
                self.walk_expression(&node.callee);
                for argument in &node.arguments {
                    self.walk_argument(argument);
                }
            }
            ChainElement::TSNonNullExpression(node) => {
                self.unwrap(node.span, node.expression.span());
                self.walk_expression(&node.expression);
            }
            ChainElement::ComputedMemberExpression(node) => {
                self.walk_expression(&node.object);
                self.walk_expression(&node.expression);
            }
            ChainElement::StaticMemberExpression(node) => {
                self.walk_expression(&node.object);
            }
            ChainElement::PrivateFieldExpression(node) => {
                self.walk_expression(&node.object);
            }
        }
    }

    fn walk_simple_assignment_target(&mut self, target: &SimpleAssignmentTarget) {
        match target {
            SimpleAssignmentTarget::TSAsExpression(node) => {
                self.unwrap(node.span, node.expression.span());
                self.walk_expression(&node.expression);
            }
            SimpleAssignmentTarget::TSSatisfiesExpression(node) => {
                self.unwrap(node.span, node.expression.span());
                self.walk_expression(&node.expression);
            }
            SimpleAssignmentTarget::TSNonNullExpression(node) => {
                self.unwrap(node.span, node.expression.span());
                self.walk_expression(&node.expression);
            }
            SimpleAssignmentTarget::TSTypeAssertion(node) => {
                self.unwrap(node.span, node.expression.span());
                self.walk_expression(&node.expression);
            }
            SimpleAssignmentTarget::ComputedMemberExpression(node) => {
                self.walk_expression(&node.object);
                self.walk_expression(&node.expression);
            }
            SimpleAssignmentTarget::StaticMemberExpression(node) => {
                self.walk_expression(&node.object);
            }
            SimpleAssignmentTarget::PrivateFieldExpression(node) => {
                self.walk_expression(&node.object);
            }
            _ => {}
        }
    }

    fn walk_argument(&mut self, argument: &Argument) {
        match argument {
            Argument::SpreadElement(spread) => self.walk_expression(&spread.argument),
            _ => {
                if let Some(expression) = argument.as_expression() {
                    self.walk_expression(expression);
                }
            }
        }
    }

    fn walk_array_element(&mut self, element: &ArrayExpressionElement) {
        match element {
            ArrayExpressionElement::SpreadElement(spread) => self.walk_expression(&spread.argument),
            ArrayExpressionElement::Elision(_) => {}
            _ => {
                if let Some(expression) = element.as_expression() {
                    self.walk_expression(expression);
                }
            }
        }
    }

    fn walk_object_key(&mut self, key: &PropertyKey) {
        if let Some(expression) = key.as_expression() {
            self.walk_expression(expression);
        }
    }

    fn walk_assignment_target(&mut self, target: &AssignmentTarget) {
        match target {
            AssignmentTarget::ArrayAssignmentTarget(target) => {
                for element in target.elements.iter().flatten() {
                    self.walk_assignment_maybe_default(element);
                }
                if let Some(rest) = &target.rest {
                    self.walk_assignment_target(&rest.target);
                }
            }
            AssignmentTarget::ObjectAssignmentTarget(target) => {
                for property in &target.properties {
                    match property {
                        AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(property) => {
                            if let Some(init) = &property.init {
                                self.walk_expression(init);
                            }
                        }
                        AssignmentTargetProperty::AssignmentTargetPropertyProperty(property) => {
                            if property.computed
                                && let Some(expression) = property.name.as_expression()
                            {
                                self.walk_expression(expression);
                            }
                            self.walk_assignment_maybe_default(&property.binding);
                        }
                    }
                }
                if let Some(rest) = &target.rest {
                    self.walk_assignment_target(&rest.target);
                }
            }
            AssignmentTarget::ComputedMemberExpression(target) => {
                self.walk_expression(&target.object);
                self.walk_expression(&target.expression);
            }
            AssignmentTarget::StaticMemberExpression(target) => {
                self.walk_expression(&target.object);
            }
            AssignmentTarget::PrivateFieldExpression(target) => {
                self.walk_expression(&target.object);
            }
            _ => {}
        }
    }

    fn walk_assignment_maybe_default(&mut self, target: &AssignmentTargetMaybeDefault) {
        if let AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(target) = target {
            self.walk_assignment_target(&target.binding);
            self.walk_expression(&target.init);
        }
    }
}

fn apply_edits(src: &str, edits: &[Edit]) -> String {
    let mut sorted: Vec<Edit> = edits.to_vec();
    sorted.sort_by(|a, b| {
        let (a_start, a_end) = a.range();
        let (b_start, b_end) = b.range();
        a_start.cmp(&b_start).then(b_end.cmp(&a_end))
    });
    apply_sorted(src, &sorted)
}

fn shifted(edit: &Edit, by: u32) -> Edit {
    match *edit {
        Edit::Delete { start, end } => Edit::Delete {
            start: start - by,
            end: end - by,
        },
        Edit::Unwrap {
            start,
            end,
            inner_start,
            inner_end,
        } => Edit::Unwrap {
            start: start - by,
            end: end - by,
            inner_start: inner_start - by,
            inner_end: inner_end - by,
        },
    }
}

/// Applies edits whose ranges are relative to `src`. Unwrap
/// replacements recurse into the inner slice with sub-edits
/// shifted into that frame, so nesting works at any depth.
fn apply_sorted(src: &str, edits: &[Edit]) -> String {
    let mut out = String::with_capacity(src.len());
    let mut cursor: u32 = 0;
    for edit in edits {
        let (start, end) = edit.range();
        if start < cursor || (start as usize) > src.len() || (end as usize) > src.len() {
            continue;
        }
        out.push_str(&src[cursor as usize..start as usize]);
        match *edit {
            Edit::Delete { .. } => {}
            Edit::Unwrap {
                inner_start,
                inner_end,
                ..
            } => {
                let inner_slice = &src[inner_start as usize..inner_end as usize];
                let inner_edits: Vec<Edit> = edits
                    .iter()
                    .filter_map(|candidate| {
                        let (c_start, c_end) = candidate.range();
                        (c_start >= inner_start
                            && c_end <= inner_end
                            && (c_start != start || c_end != end))
                            .then(|| shifted(candidate, inner_start))
                    })
                    .collect();
                out.push_str(&apply_sorted(inner_slice, &inner_edits));
            }
        }
        cursor = end;
    }
    out.push_str(&src[cursor as usize..]);
    out
}

/// Transpiles TypeScript source to plain JS by splicing type
/// syntax out of the original text (span edits from the oxc AST).
pub fn transpile_ts(source: &str, path: &std::path::Path) -> Result<String, String> {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.panicked {
        let detail = parsed
            .errors
            .first()
            .map(|error| format!("{error}"))
            .unwrap_or_else(|| "parse error".to_string());
        return Err(format!("TypeScript parse failed: {detail}"));
    }
    let mut stripper = Stripper {
        src: source,
        edits: Vec::new(),
        error: None,
    };
    stripper.walk_program(&parsed.program);
    if let Some(error) = stripper.error {
        return Err(error);
    }
    let output = apply_edits(source, &stripper.edits);
    // The rewrite must parse as plain JS; otherwise fail closed
    // with the parse diagnostic instead of feeding broken JS to
    // the engine.
    let check_allocator = Allocator::default();
    let check_type = if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext == "tsx" || ext == "jsx")
    {
        SourceType::jsx()
    } else {
        SourceType::mjs()
    };
    let checked = Parser::new(&check_allocator, &output, check_type).parse();
    if checked.panicked || !checked.errors.is_empty() {
        let detail = checked
            .errors
            .first()
            .map(|error| format!("{error}"))
            .unwrap_or_else(|| "parse error".to_string());
        return Err(format!(
            "TypeScript type stripping produced invalid JS: {detail}"
        ));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn strip(source: &str) -> Result<String, String> {
        transpile_ts(source, Path::new("plugin.ts"))
    }

    #[test]
    fn strips_annotations_and_interfaces() {
        let source =
            "interface Cfg { x: number }\nconst cfg: Cfg = { x: 1 };\nexport default cfg;\n";
        let out = strip(source).unwrap();
        assert!(!out.contains("interface"), "{out}");
        assert!(!out.contains(": Cfg"), "{out}");
        assert!(out.contains("const cfg = { x: 1 }"), "{out}");
    }

    #[test]
    fn unwraps_as_satisfies_and_nonnull() {
        let source =
            "const a = value as string;\nconst b = value!;\nconst c = value satisfies string;\n";
        let out = strip(source).unwrap();
        assert!(out.contains("const a = value;"), "{out}");
        assert!(out.contains("const b = value;"), "{out}");
        assert!(out.contains("const c = value;"), "{out}");
    }

    #[test]
    fn strips_generics_and_class_modifiers() {
        let source = "class Foo<T> extends Bar<T> implements Baz {\n  private readonly x: number = 1;\n  greet(name?: string): string { return name ?? \"hi\"; }\n}\nconst y = foo<number>(1);\n";
        let out = strip(source).unwrap();
        assert!(!out.contains("implements"), "{out}");
        assert!(!out.contains("private"), "{out}");
        assert!(!out.contains("<number>"), "{out}");
        assert!(out.contains("x = 1"), "{out}");
    }

    #[test]
    fn drops_this_parameter_and_type_imports() {
        let source =
            "import type { Cfg } from \"./cfg\";\nfunction f(this: Cfg, a: string) { return a; }\n";
        let out = strip(source).unwrap();
        assert!(!out.contains("import type"), "{out}");
        assert!(
            out.contains("function f(") && out.contains("return a"),
            "{out}"
        );
        assert!(!out.contains("this:"), "{out}");
    }

    #[test]
    fn strips_abstract_overload_and_declare_members() {
        let source = "abstract class Base {\n  abstract make(n: number): string;\n  declare hidden: number;\n  concrete(x: string) { return x; }\n}\ndeclare function ambient(): void;\nfunction overloaded(a: string): string;\nfunction overloaded(a: number): number { return a; }\n";
        let out = strip(source).unwrap();
        assert!(out.contains("class Base"), "{out}");
        assert!(!out.contains("abstract"), "{out}");
        assert!(!out.contains("declare"), "{out}");
        assert!(!out.contains("ambient"), "{out}");
        assert!(out.contains("concrete(x)"), "{out}");
        assert!(out.contains("function overloaded(a)"), "{out}");
    }

    #[test]
    fn enums_are_unsupported() {
        let err = strip("enum E { A }\n").unwrap_err();
        assert!(err.contains("not supported"), "{err}");
    }
}
