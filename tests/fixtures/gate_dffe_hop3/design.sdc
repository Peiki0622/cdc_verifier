create_clock -name clk_a -period 10 [get_ports clk_a]
create_clock -name clk_b -period 14 [get_ports clk_b]
set_clock_groups -asynchronous -group {clk_a} -group {clk_b}
set_input_delay 1 -clock clk_a [get_ports {en gate_en rst_n}]
