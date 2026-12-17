# Valid and broken R mixed, one construct per block, for
# tests/undefined_variable_golden.rs. Most names the checks must keep are
# spelled `u_<something>`; mixed.expected lists the findings.

# Assignment targets in every direction, and names used before definition.
a1 <- u_rhs1
a2 = u_rhs2
a3 <<- u_rhs3
u_rhs4 -> a4
u_rhs5 ->> a5
print(later)
later <- 1

# Named-argument labels, parameter names, and defaults.
f1 <- function(p1, p2 = p1, p3 = u_default, p4 = function(q = p1) q) {
  list(label = p1, other = u_body, p2, p3, p4)
}
f2 <- function(values_from = value) {
  rlang::enquo(values_from)
}
f3 <- function(routine = u_native) .Call(routine)
f4 <- function(x = u_late_helper) x
u_late_helper <- function() 1
f5 <- function(x = y) {
  y <- 1
  x
}

# Namespace and member access.
stats::median(u_ns_arg)
base:::sum(1)
obj <- list()
obj$field
obj@slot
obj$field$u_not_member
u_lhs_of_dollar$field

# box and import declarations.
box::use(pkg = some / module[member_a, renamed = member_b])
box::use(./local_module)
box::export(exported_name)
import::from(somepkg, imported_a, alias = imported_b)
member_a(u_box_arg)

# targets declarations.
targets::tar_target(target_name, u_target_command)
tarchetypes::tar_file(file_target, "path.csv")
target_name

# Destructuring.
c(d1, c(d2, d3)) %<-% list(1, list(2, 3))
d4 %<~% u_lazy_value
c(named = d5) %<-% list(1)
print(d1, d2, d3, d4)

# Pipes and their pronouns.
p_1 <- obj %>% head(.)
p_2 <- obj %<>% head(.)
p_3 <- . %>% head() %>% tail()
p_4 <- obj |> head(x = _)
p_5 <- obj %$% cor(column_a, column_b)
p_6 <- obj %$% u_undefined_fn(column_c)
p_7 <- do(obj, head(.))
p_8 <- head(.)
p_9 <- obj |> head(_)

# Formulas.
m1 <- y ~ x1 + x2
m2 <- ~ u_formula_only

# .Internal routine calls.
g1 <- function(env) .Internal(getRegisteredNamespace(env))
g2 <- function() .Internal(u_routine(u_routine_arg))

# Replacement functions.
v1 <- 1:3
names(v1) <- c("a", "b", "c")
u_setter(v1) <- 2

# Reference classes and S3 specials.
Account <- setRefClass("Account",
  fields = list(balance = "numeric"),
  methods = list(
    deposit = function(x) {
      balance <<- balance + x
      .self$validate()
      callSuper()
      invisible(.self)
    },
    validate = function() {
      if (balance < 0) stop(u_message)
    }
  )
)
print.myclass <- function(x, ...) {
  .Generic
  NextMethod()
}
.Generic

# Call arguments that may be captured.
some_verb(u_maybe_masked, label = u_named_masked)
unknown_fn(u_call_head(u_inner))

# Broken lines between valid ones.
x_ok <- 1
u_arrow => 1
f_ok <- function() NULL
f_ok(u_trailing, )
)
y_ok <- )
u_after_paren
z_ok <- 1 +* 2
1 -> ; u_semicolon_target
2 -> u_right_target
-> u_lone_right_target
->> u_lone_double_right_target
x_ok ->> u_double_right_target
-> # comment
  u_after_comment
k_ok <- 3
u_last
w_ok <- (u_unclosed
