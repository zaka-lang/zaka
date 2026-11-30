//! A switch over one integer, read back from the `if` chain it lowers to, so
//! a backend can jump through a table in place of testing each case.
//!
//! The chain qualifies when each test is `subject == constant`, or several
//! such tests joined with `or`, on one read of a place, and the constants are
//! four or more and close together.

use zakac_rust_sugars::do_if;
use zakac_rust_sugars::ret_if;
use zakac_rust_sugars::tern;
use zakac_semcheck::kind::DataKind;
use zakac_semcheck::value::Value;

use crate::ir::CmpOp;
use crate::ir::Expr;
use crate::ir::ExprNode;
use crate::ir::LogicOp;
use crate::ir::Stmt;

/// The fewest distinct cases that make a table.
const MIN_CASES: usize = 4;

/// The most rows a table holds.
const MAX_ROWS: i128 = 1024;

/// A switch that jumps through a table.
pub struct Table<'a>
{
    /// The value the switch tests: a read of a place, of an integer kind.
    pub subject: &'a Expr,
    /// The smallest case.
    pub low: Value,
    /// For each value from `low` on, the arm it runs, or `None` for the
    /// default.
    pub rows: Vec<Option<usize>>,
    /// The cases of each arm, with its statements.
    pub arms: Vec<(Vec<Value>, &'a [Stmt])>,
    /// The statements when no case equals the subject.
    pub default: &'a [Stmt],
}

/// The table of an `if` statement, when it is a switch dense enough for one.
///
/// # Arguments
///
/// * `cond` - The condition of the `if`.
/// * `then` - Its statements when the condition holds.
/// * `els` - Its statements when it does not.
///
/// # Returns
///
/// The table, or `None` for another `if`.
pub fn table<'a>(cond: &'a Expr, then: &'a [Stmt], els: &'a [Stmt])
-> Option<Table<'a>>
{
    let subject = first_lhs(cond).filter(|s| plain_int(s))?;
    let mut arms = vec![(cases_of(cond, subject)?, then)];
    let mut rest = els;
    while let [Stmt::If { cond, then, els, .. }] = rest
    {
        let Some(cases) = cases_of(cond, subject)
        else
        {
            break;
        };
        arms.push((cases, then.as_slice()));
        rest = els;
    }
    let (low, rows) = rows_of(&arms)?;
    let low = arms.iter().flat_map(|(c, _)| c).find(|v| number(**v) == Some(low))?;
    Some(Table { subject, low: *low, rows, arms, default: rest })
}

/// The bits of a value as an unsigned number of its width: what a jump
/// through a table compares.
///
/// # Arguments
///
/// * `v` - An integer.
/// * `platform` - Bit count of the platform-sized kinds.
///
/// # Returns
///
/// The bits, or 0 for a value that is no integer.
pub fn unsigned_bits(v: Value, platform: u16) -> u128
{
    tern!(let Value::Int { raw, .. } = v, raw & mask(v, platform), 0)
}

/// The bits of the width of an integer, all set.
///
/// # Arguments
///
/// * `v` - An integer.
/// * `platform` - Bit count of the platform-sized kinds.
///
/// # Returns
///
/// The mask, or 0 for a value that is no integer.
fn mask(v: Value, platform: u16) -> u128
{
    let Value::Int { kind, .. } = v
    else
    {
        return 0;
    };
    let bits = kind.bits(platform);
    tern!(bits >= 128, u128::MAX, (1u128 << bits) - 1)
}

impl Table<'_>
{
    /// Each value a case names, as the bits of its width, with the arm it
    /// runs: the first arm that names it.
    ///
    /// # Arguments
    ///
    /// * `platform` - Bit count of the platform-sized kinds.
    ///
    /// # Returns
    ///
    /// The values and their arms, the smallest value first.
    pub fn values(&self, platform: u16) -> Vec<(u128, usize)>
    {
        let (low, mask) = (unsigned_bits(self.low, platform), mask(self.low, platform));
        let rows = self.rows.iter().enumerate();
        let pair = |(i, row): (usize, &Option<usize>)| {
            row.map(|arm| (low.wrapping_add(i as u128) & mask, arm))
        };
        rows.filter_map(pair).collect()
    }
}

/// The left operand of the first comparison of a condition.
///
/// # Arguments
///
/// * `cond` - The condition.
///
/// # Returns
///
/// The operand, or `None` for a condition that starts with no comparison.
fn first_lhs(cond: &Expr) -> Option<&Expr>
{
    match &cond.node
    {
        ExprNode::Compare { lhs, .. } => Some(lhs),
        ExprNode::Logic { op: LogicOp::Or, lhs, .. } => first_lhs(lhs),
        _ => None,
    }
}

/// Whether a subject can be tested once for each case: a read of a place,
/// of an integer kind.
///
/// # Arguments
///
/// * `e` - The subject.
///
/// # Returns
///
/// `true` for such a read.
fn plain_int(e: &Expr) -> bool
{
    matches!(e.node, ExprNode::Read(_)) && matches!(e.kind, DataKind::Int(_))
}

/// The cases a condition tests the subject against.
///
/// # Arguments
///
/// * `cond` - The condition.
/// * `subject` - The subject.
///
/// # Returns
///
/// The constants, or `None` when the condition is not `subject == constant`
/// joined with `or`.
fn cases_of(cond: &Expr, subject: &Expr) -> Option<Vec<Value>>
{
    match &cond.node
    {
        ExprNode::Compare { op: CmpOp::Eq, lhs, rhs } if **lhs == *subject =>
        {
            let ExprNode::Const(v) = rhs.node
            else
            {
                return None;
            };
            number(v).map(|_| vec![v])
        }
        ExprNode::Logic { op: LogicOp::Or, lhs, rhs } =>
        {
            let mut cases = cases_of(lhs, subject)?;
            cases.extend(cases_of(rhs, subject)?);
            Some(cases)
        }
        _ => None,
    }
}

/// The number an integer constant holds.
///
/// # Arguments
///
/// * `v` - The constant.
///
/// # Returns
///
/// The number, or `None` for a constant that is no integer.
fn number(v: Value) -> Option<i128>
{
    tern!(let Value::Int { raw, .. } = v, Some(raw as i128), None)
}

/// The rows of a table: the smallest case, and the arm of each value from it
/// on, the first arm that names a value taking it.
///
/// # Arguments
///
/// * `arms` - The cases of each arm.
///
/// # Returns
///
/// The smallest case and the rows, or `None` when the cases are too few or
/// too far apart.
fn rows_of(arms: &[(Vec<Value>, &[Stmt])]) -> Option<(i128, Vec<Option<usize>>)>
{
    let numbered = arms.iter().enumerate().flat_map(|(i, (cases, _))| {
        cases.iter().filter_map(move |v| number(*v).map(|n| (n, i)))
    });
    let numbered: Vec<(i128, usize)> = numbered.collect();
    let low = numbered.iter().map(|(n, _)| *n).min()?;
    let high = numbered.iter().map(|(n, _)| *n).max()?;
    let span = high - low + 1;
    ret_if!(span > MAX_ROWS, None);
    let mut rows = vec![None; span as usize];
    for (n, arm) in numbered
    {
        let row = &mut rows[(n - low) as usize];
        do_if!(row.is_none(), *row = Some(arm));
    }
    let distinct = rows.iter().flatten().count();
    let dense = distinct >= MIN_CASES && span <= 2 * distinct as i128;
    tern!(dense, Some((low, rows)), None)
}
