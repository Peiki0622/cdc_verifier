create_clock -name clk_a -period 10.0 [get_ports clk_a]
create_clock -name clk_b -period 13.0 [get_ports clk_b]
set_clock_groups -logically_exclusive -group {clk_a} -group {clk_b}
set_input_delay -clock clk_a 1.0 [get_ports {sel_in d_in}]
