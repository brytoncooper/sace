import ts from "typescript";

export interface RenameResult {
  body: string;
  replacements: number;
}

/** Nodes that open a lexical scope a shadowing declaration is confined to. */
function isScopeNode(node: ts.Node): boolean {
  return (
    ts.isSourceFile(node) ||
    ts.isBlock(node) ||
    ts.isModuleBlock(node) ||
    ts.isCaseBlock(node) ||
    ts.isForStatement(node) ||
    ts.isForInStatement(node) ||
    ts.isForOfStatement(node) ||
    ts.isCatchClause(node) ||
    ts.isFunctionLike(node) ||
    ts.isClassLike(node)
  );
}

function functionScopeOf(node: ts.Node): ts.Node {
  let cur: ts.Node | undefined = node.parent;
  while (cur && !(ts.isFunctionLike(cur) || ts.isSourceFile(cur) || ts.isModuleBlock(cur))) cur = cur.parent;
  return cur ?? node.getSourceFile();
}

function nearestScopeOf(node: ts.Node): ts.Node {
  let cur: ts.Node | undefined = node.parent;
  while (cur && !isScopeNode(cur)) cur = cur.parent;
  return cur ?? node.getSourceFile();
}

/** Identifier positions that name a property / member, not a binding (`o.x`, `{ x: 1 }`, `x(): void`). */
function isMemberName(id: ts.Identifier): boolean {
  const p = id.parent;
  if (ts.isPropertyAccessExpression(p) && p.name === id) return true;
  if (ts.isQualifiedName(p) && p.right === id) return true;
  if (
    (ts.isPropertyAssignment(p) ||
      ts.isPropertyDeclaration(p) ||
      ts.isPropertySignature(p) ||
      ts.isMethodDeclaration(p) ||
      ts.isMethodSignature(p) ||
      ts.isGetAccessorDeclaration(p) ||
      ts.isSetAccessorDeclaration(p) ||
      ts.isEnumMember(p) ||
      ts.isPropertyAccessChain(p)) &&
    p.name === id
  ) {
    return true;
  }
  if (ts.isJsxAttribute(p) && p.name === id) return true;
  if (ts.isBindingElement(p) && p.propertyName === id) return true;
  if (ts.isLabeledStatement(p) || ts.isBreakOrContinueStatement(p)) return true;
  // `import { a as b }` / `export { a as b }`: the exported side (`propertyName` for imports,
  // `name` for exports) is a module-level name — renamed; the local alias of an import is not ours.
  if (ts.isImportSpecifier(p) && p.propertyName !== undefined && p.name === id) return true;
  if (ts.isExportSpecifier(p) && p.propertyName !== undefined && p.name === id) return true;
  return false;
}

/**
 * The scope a nested declaration of `id` shadows, or `null` when `id` is not a declaration name.
 * `isTopLevelDefinition` declarations (the renamed symbol itself) shadow nothing.
 */
function shadowScope(id: ts.Identifier, isDefinitionBody: boolean): ts.Node | null {
  const p = id.parent;
  const topLevel = (decl: ts.Node): boolean => {
    let stmt: ts.Node = decl;
    if (ts.isVariableDeclaration(stmt) && ts.isVariableDeclarationList(stmt.parent)) stmt = stmt.parent.parent;
    return ts.isSourceFile(stmt.parent);
  };
  if (ts.isParameter(p) && p.name === id) return p.parent;
  if (ts.isBindingElement(p) && p.name === id) {
    let decl: ts.Node = p;
    while (ts.isBindingElement(decl) || ts.isObjectBindingPattern(decl) || ts.isArrayBindingPattern(decl)) {
      decl = decl.parent;
    }
    if (ts.isParameter(decl)) return decl.parent;
    if (ts.isVariableDeclaration(decl)) {
      if (isDefinitionBody && topLevel(decl)) return null;
      return nearestScopeOf(decl);
    }
    return nearestScopeOf(decl);
  }
  if (ts.isVariableDeclaration(p) && p.name === id) {
    if (isDefinitionBody && topLevel(p)) return null;
    const list = p.parent;
    const isVar = ts.isVariableDeclarationList(list) && (list.flags & (ts.NodeFlags.Let | ts.NodeFlags.Const)) === 0;
    return isVar ? functionScopeOf(p) : nearestScopeOf(p);
  }
  if (
    (ts.isFunctionDeclaration(p) ||
      ts.isClassDeclaration(p) ||
      ts.isEnumDeclaration(p) ||
      ts.isInterfaceDeclaration(p) ||
      ts.isTypeAliasDeclaration(p) ||
      ts.isModuleDeclaration(p)) &&
    p.name === id
  ) {
    if (isDefinitionBody && ts.isSourceFile(p.parent)) return null;
    return nearestScopeOf(p);
  }
  if ((ts.isFunctionExpression(p) || ts.isClassExpression(p)) && p.name === id) return p;
  if (ts.isTypeParameterDeclaration(p) && p.name === id) return p.parent;
  if (ts.isCatchClause(p.parent) && ts.isVariableDeclaration(p)) return p.parent;
  return null;
}

/** A single identifier token (contextual keywords such as `type` / `of` are valid names). */
function isIdentifierText(name: string): boolean {
  if (name.length === 0) return false;
  const scanner = ts.createScanner(ts.ScriptTarget.Latest, true, ts.LanguageVariant.Standard, name);
  const kind = scanner.scan();
  const isName =
    kind === ts.SyntaxKind.Identifier ||
    (kind >= ts.SyntaxKind.AbstractKeyword && kind <= ts.SyntaxKind.LastKeyword);
  return isName && scanner.getTokenEnd() === name.length;
}

function isWithin(node: ts.Node, scope: ts.Node): boolean {
  return node.pos >= scope.pos && node.end <= scope.end;
}

function parseBody(body: string): ts.SourceFile {
  const sf = ts.createSourceFile("__rename__.ts", body, ts.ScriptTarget.Latest, true, ts.ScriptKind.TS);
  const diags = (sf as unknown as { parseDiagnostics?: ts.Diagnostic[] }).parseDiagnostics ?? [];
  if (diags.length === 0) return sf;
  const tsx = ts.createSourceFile("__rename__.tsx", body, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  const tsxDiags = (tsx as unknown as { parseDiagnostics?: ts.Diagnostic[] }).parseDiagnostics ?? [];
  return tsxDiags.length < diags.length ? tsx : sf;
}

/**
 * AST-aware rename of the top-level symbol `oldName` -> `newName` inside one symbol body (or import
 * line). Only genuine identifier references / declarations are rewritten — never string literals,
 * template text, comments, regex literals, member names (`o.oldName`, `{ oldName: 1 }`), or longer
 * identifiers containing `oldName`. Shorthand properties keep their key (`{ oldName }` ->
 * `{ oldName: newName }`). Nested declarations that shadow `oldName` (parameters, locals, inner
 * functions) keep their scope untouched. All other bytes are preserved exactly.
 *
 * `isDefinition`: the body IS the renamed symbol's declaration, so its own top-level name is renamed
 * instead of being treated as a shadowing declaration.
 */
export function renameSymbolBody(body: string, oldName: string, newName: string, isDefinition: boolean): RenameResult {
  if (!oldName || oldName === newName || !body.includes(oldName)) return { body, replacements: 0 };
  if (!isIdentifierText(newName)) {
    throw new Error(`rename_symbol_body: \`${newName}\` is not a valid TypeScript identifier`);
  }
  const sf = parseBody(body);
  const ids: ts.Identifier[] = [];
  const visit = (node: ts.Node): void => {
    if (ts.isIdentifier(node) && node.text === oldName) ids.push(node);
    ts.forEachChild(node, visit);
  };
  visit(sf);

  const shadowed: ts.Node[] = [];
  for (const id of ids) {
    const scope = shadowScope(id, isDefinition);
    if (scope) shadowed.push(scope);
  }

  const edits: Array<{ start: number; end: number; text: string }> = [];
  for (const id of ids) {
    if (isMemberName(id)) continue;
    if (shadowed.some((scope) => isWithin(id, scope))) continue;
    const start = id.getStart(sf);
    if (ts.isShorthandPropertyAssignment(id.parent) && id.parent.name === id) {
      edits.push({ start, end: id.end, text: `${oldName}: ${newName}` });
    } else {
      edits.push({ start, end: id.end, text: newName });
    }
  }
  edits.sort((a, b) => b.start - a.start);
  let out = body;
  for (const e of edits) out = out.slice(0, e.start) + e.text + out.slice(e.end);
  return { body: out, replacements: edits.length };
}

