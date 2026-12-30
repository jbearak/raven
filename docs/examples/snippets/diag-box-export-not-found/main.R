box::use(./modules/summaries)
summaries$winsorize(c(1, 2, 3, 100))

box::use(./modules/summaries[trimmed_mean, winsorize])

trimmed_mean(c(1, 2, 3, 100))
