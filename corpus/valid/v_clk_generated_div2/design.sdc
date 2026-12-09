create_clock -name clk_a -period 10.0 [get_ports clk_a]
create_generated_clock -name clk_div2 -master_clock clk_a -source [get_ports clk_a] -divide_by 2 [get_nets clk_div2]
set_input_delay -clock clk_a 1.0 [get_ports d_in]
